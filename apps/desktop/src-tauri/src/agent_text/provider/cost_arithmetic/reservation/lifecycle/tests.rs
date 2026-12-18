use super::*;
use super::super::super::{ClassPrice, InputClasses, Rate};
use crate::agent_text::{
    AdapterPayload, Cleanup, CleanupPart, ErrorCode, Frame, Host, Identity, Payload, Policy,
    Start, State, UiSession,
};

const OWNER: Owner = Owner { instance: 5, generation: 1 };
const DAY: u64 = 86_400;
const MAX: u128 = u128::MAX;
const R: Request = Request {
    attempt: 1, operation: 1, owner: OWNER, scope: 1, model: 1,
    versions: Versions { price: 1, budget: 1, rate: 1 },
    input: 128, output: 64,
};
const NEXT: Request = Request { attempt: 4, operation: 4, ..R };
const LOW: Usage = Usage {
    input: 100, cached: 20, write_30m: 30, write_12h: 10, total_writes: Some(40),
    output: 10, reasoning: 4, total_tokens: 110, extra_micro_usd: Some(0),
};
const HIGH: Usage = Usage {
    input: 0, cached: 0, write_30m: 0, write_12h: 0, total_writes: Some(0),
    output: 150, reasoning: 0, total_tokens: 150, extra_micro_usd: Some(0),
};
const WINDOW: Window = Window { origin: 0, width: 10 };

fn sample(utc: u64, tick: u64) -> Sample {
    Sample { utc, tick, epoch: 1, continuous: true }
}

fn book(day: u128) -> Book {
    let price = |n, d| ClassPrice::Allowed(Rate::new(n, d).unwrap());
    let prices = Prices {
        input: InputClasses {
            uncached: price(1, 1), cached: price(1, 10), write_30m: price(5, 4), write_12h: price(5, 2),
        },
        output: Some(Rate::new(4, 1).unwrap()), extras: Some(ExtraCharges::Capped(0)),
    };
    let limits = Traffic { requests: 10, input: 4096, output: 4096 };
    let mut catalog = Catalog::default();
    for scope in [1, 2] {
        catalog.selected.insert((scope, 1), R.versions);
        catalog.prices.insert((scope, 1, 1), prices, u64::MAX).unwrap();
        catalog.budgets.insert((scope, 1), Budget { request: MAX, day, month: MAX }, u64::MAX).unwrap();
        catalog.rates.insert((scope, 1), RatePolicy { window: WINDOW, limits }, u64::MAX).unwrap();
    }
    Book {
        owner: OWNER, issued: BTreeMap::new(), last_id: 0, catalog, locked: None,
        clock: Clock { previous: sample(0, 0), sample: sample(0, 0),
            max_utc_step: 60 * DAY, max_tick_step: 100 },
        accounts: Accounts::default(),
    }
}

fn replacement() -> Book {
    let mut b = book(MAX);
    b.owner = Owner { instance: 6, generation: 2 };
    let fresh = Sample { epoch: 2, ..sample(0, 0) };
    b.clock.previous = fresh;
    b.clock.sample = fresh;
    b
}

// Independent fold over immutable operations, never over the writer's counters.
// Each act! checks both the persisted totals and the owner's conservative view.
fn audit(m: &Lifecycle) {
    let mut rebuilt = Accounts::default();
    let mut amount = BTreeMap::new();
    let mut usage = BTreeMap::new();
    let mut billed = BTreeMap::new();
    let mut rows: Vec<_> = m.journal.entries.values().collect();
    rows.sort_by_key(|r| r.revision);
    let mut revision = 0;
    let mut sequence = 0;
    let mut proofs = BTreeSet::new();
    for row in rows {
        let t = row.ticket;
        let req = t.request;
        let id = req.attempt;
        assert_eq!(m.journal.entries.get(&t.operation), Some(row));
        assert_eq!(m.book.issued.get(&t.operation), Some(&req.owner));
        assert_eq!(t.prior, revision);
        revision += 1;
        assert_eq!(row.revision, revision);
        assert!(t.sequence > sequence && t.sequence <= m.journal.last_ticket);
        sequence = t.sequence;
        assert_eq!(row.original.request, req);
        assert_eq!(t.bound, row.original.amount);
        assert_eq!(row.before, amount.get(&id).copied().unwrap_or(0));
        match t.action {
            Action::ReserveIntent => {
                let r = row.original;
                assert_eq!(t.operation, req.operation);
                assert_eq!(m.book.issued.get(&id), Some(&req.owner));
                assert!(rebuilt.records.insert(id, r).is_none());
                assert!(rebuilt.operations.insert((req.owner, req.operation), id).is_none());
                rebuilt.sequence += 1;
                assert_eq!(r.sequence, rebuilt.sequence);
                rebuilt.shapes.insert(req.scope, WINDOW);
                let traffic = rebuilt.traffic.entry((req.scope, r.epoch, r.window)).or_default();
                traffic.requests += 1;
                traffic.input += req.input;
                traffic.output += req.output;
                amount.insert(id, r.amount);
            }
            Action::Usage(report) => {
                assert!(usage.insert(id, report.estimate).is_none());
                assert!(!billed.contains_key(&id));
                amount.insert(id, row.original.amount.max(report.estimate));
            }
            Action::Final(p) => {
                assert_eq!((p.request, p.prior, p.operation), (req, t.prior, t.operation));
                assert!(proofs.insert(p.reference));
                assert!(rebuilt.finalized.insert(id));
                assert!(billed.insert(id, t.operation).is_none());
                amount.insert(id, p.billed);
            }
        }
        assert_eq!(rebuilt.records[&id], row.original);
        assert_eq!(row.after, amount[&id]);
        if m.view.stop != Some(Stop::Recovery) && !m.view.acknowledged.contains(&t.operation) {
            assert_eq!(m.view.pending, Some(t));
        }
    }
    assert_eq!(revision, m.journal.revision);
    for (&id, r) in &rebuilt.records {
        let scope = r.request.scope;
        *rebuilt.days.entry((scope, r.day)).or_default() += amount[&id];
        *rebuilt.months.entry((scope, r.month)).or_default() += amount[&id];
        let high = m.view.high.get(&id).copied().unwrap_or(0);
        let mut held = amount[&id];
        if !billed.get(&id).is_some_and(|op| m.view.acknowledged.contains(op)) {
            held = held.max(r.amount).max(usage.get(&id).copied().unwrap_or(0)).max(high);
        }
        if let Some(Ticket { action: Action::Final(p), .. }) = m.view.pending {
            if p.request.attempt == id { held = held.max(p.billed); }
        }
        if let Some(conflict) = m.view.conflicts.get(&id) {
            assert!(high >= conflict.estimate);
            assert!(m.safety().is_err());
            held = held.max(high);
        }
        assert_eq!(m.held(id), Some(held));
    }
    assert_eq!(rebuilt, m.book.accounts);
    for op in &m.view.acknowledged { assert!(m.journal.entries.contains_key(op)); }
    if let Some(t) = m.view.pending {
        assert!(!m.view.acknowledged.contains(&t.operation));
        if !amount.contains_key(&t.request.attempt) {
            let possible = (m.view.stop == Some(Stop::Uncertain)).then_some(t.bound);
            assert_eq!(m.held(t.request.attempt), possible);
        }
    }
}

macro_rules! act {
    ($m:ident.$method:ident($($arg:expr),* $(,)?)) => {{
        let result = $m.$method($($arg),*);
        audit(&$m);
        result
    }};
}

fn fixture(day: u128) -> Lifecycle {
    let mut b = book(day);
    for id in 1..=8 { assert_eq!(b.issue(), Ok(id)); }
    let m = Lifecycle::new(b);
    audit(&m);
    m
}

fn publish(m: &mut Lifecycle, t: Ticket) -> Receipt {
    let row = act!(m.write(t, None)).unwrap();
    assert_eq!(m.view.pending, Some(t));
    assert_eq!(act!(m.observe_ack(row)), Ok(true));
    row
}

fn reserved(day: u128) -> Lifecycle {
    let mut m = fixture(day);
    let t = act!(m.submit_reservation(R)).unwrap();
    let row = publish(&mut m, t);
    assert_eq!(row.after, 579);
    m
}

fn reported(day: u128) -> Lifecycle {
    let mut m = reserved(day);
    let u = act!(m.submit_usage(R, 2, Some(LOW))).unwrap();
    publish(&mut m, u);
    m
}

fn evidence(m: &mut Lifecycle, op: u64, billed: u128) -> Proof {
    let proof = Proof { reference: 71, request: R, operation: op, prior: m.journal.revision, billed };
    m.authority.writer = Some(OWNER);
    m.authority.evidence.insert(proof.reference, proof);
    proof
}

fn adjusted(day: u128) -> Lifecycle {
    let mut m = reported(day);
    let p = evidence(&mut m, 3, 150);
    let t = act!(m.submit_adjustment(p)).unwrap();
    assert_eq!(act!(m.submit_adjustment(p)), Ok(t));
    let row = publish(&mut m, t);
    assert_eq!((row.before, row.after, row.before - row.after), (579, 150, 429));
    m
}

fn blocked(m: &mut Lifecycle) {
    let before = m.snapshot();
    let pending = m.view.pending;
    let fresh = Request { attempt: 8, operation: 8, owner: m.book.owner, ..R };
    assert!(act!(m.submit_reservation(fresh)).is_err());
    assert_eq!(before, m.snapshot());
    assert_eq!(pending, m.view.pending);
}

#[test]
fn a5_replay_each_boundary_once() {
    let mut m = fixture(MAX);
    let t = act!(m.submit_reservation(R)).unwrap();
    assert_eq!(m.book.accounts, Accounts::default());
    assert_eq!(act!(m.submit_reservation(R)), Ok(t));
    blocked(&mut m);
    let row = act!(m.write(t, None)).unwrap();
    let committed = m.snapshot();
    for expected in [true, false] {
        assert_eq!(act!(m.submit_reservation(R)), Ok(t));
        assert_eq!(act!(m.write(t, None)), Ok(row));
        assert_eq!(act!(m.observe_ack(row)), Ok(expected));
        assert_eq!(m.snapshot(), committed);
    }
    assert_eq!((m.journal.last_ticket, m.journal.revision, m.book.accounts.sequence), (1, 1, 1));
    assert_eq!(m.book.accounts.traffic[&(1, 1, 0)], Traffic { requests: 1, input: 128, output: 64 });
    assert_eq!(m.book.accounts.days[&(1, 0)], 579);
    assert_eq!(m.book.accounts.months[&(1, 1)], 579);
    blocked(&mut m);
}

#[test]
fn a9_forgery_and_single_field_mutations_do_not_consume_the_ticket() {
    let mut m = fixture(MAX);
    let t = act!(m.submit_reservation(R)).unwrap();
    let template = reserved(MAX).journal.entries[&1];
    assert_eq!(act!(m.observe_ack(template)), Err(Error::Invalid));
    assert!(m.journal.entries.is_empty());
    let altered = (0..16).map(|mutation| {
        let mut bad = t;
        match mutation {
            0 => bad.request.owner.instance += 1,
            1 => bad.request.owner.generation += 1,
            2 => bad.request.attempt += 1,
            3 => bad.operation += 1,
            4 => bad.sequence += 1,
            5 => bad.prior += 1,
            6 => bad.request.versions.price += 1,
            7 => bad.request.versions.budget += 1,
            8 => bad.request.versions.rate += 1,
            9 => bad.request.model += 1,
            10 => bad.request.scope += 1,
            11 => bad.request.input += 1,
            12 => bad.request.output += 1,
            13 => bad.request.operation += 1,
            14 => bad.bound += 1,
            _ => bad.action = Action::Usage(reported(MAX).journal.usage(1).unwrap()),
        }
        bad
    }).collect::<Vec<_>>();
    for &bad in &altered {
        assert!(act!(m.write(bad, None)).is_err());
        assert_eq!(m.view.pending, Some(t));
        assert_eq!(act!(m.observe_ack(Receipt { ticket: bad, ..template })), Err(Error::Invalid));
    }
    let row = act!(m.write(t, None)).unwrap();
    let before = m.snapshot();
    let mut invalid: Vec<_> = altered.into_iter().map(|ticket| Receipt { ticket, ..row }).collect();
    for mutation in 0..9 {
        let mut bad = row;
        match mutation {
            0 => bad.revision += 1,
            1 => bad.original.day += 1,
            2 => bad.original.month += 1,
            3 => bad.original.amount += 1,
            4 => bad.original.window += 1,
            5 => bad.original.epoch += 1,
            6 => bad.after += 1,
            7 => bad.original.extra_cap += 1,
            _ => bad.original.sequence += 1,
        }
        invalid.push(bad);
    }
    for bad in invalid {
        assert_eq!(act!(m.observe_ack(bad)), Err(Error::Invalid));
        assert_eq!(m.view.pending, Some(t));
        assert_eq!(m.snapshot(), before);
    }
    act!(m.stop(t, Stop::Mismatch)).unwrap();
    assert_eq!(act!(m.observe_ack(row)), Ok(true));
    assert_eq!(m.view.stop, Some(Stop::Mismatch));
    assert!(!act!(m.confirmed_reservation(R)));
    blocked(&mut m);
}

#[test]
fn a11_cross_scope_guards_and_both_uncertain_cuts() {
    let other = Request { scope: 2, ..NEXT };
    for cut in 0..5 {
        let mut m = fixture(MAX);
        let mut req = R;
        if cut == 0 {
            let price = m.book.catalog.prices.0.get_mut(&(1, 1, 1)).unwrap();
            price.0.input = InputClasses {
                uncached: ClassPrice::Allowed(Rate::new(0, 1).unwrap()),
                cached: ClassPrice::Excluded, write_30m: ClassPrice::Excluded,
                write_12h: ClassPrice::Excluded,
            };
            req.output = 0;
        }
        let t = act!(m.submit_reservation(req)).unwrap();
        match cut {
            0 => assert_eq!(publish(&mut m, t).after, 0),
            1 => (), // still pending
            2 => assert_eq!(act!(m.write(t, Some(Stop::Uncertain))), Err(Error::Stopped(Stop::Uncertain))),
            3 => {
                let receipt = act!(m.write(t, None)).unwrap();
                act!(m.stop(t, Stop::Uncertain)).unwrap();
                assert_eq!(m.held(1), Some(579));
                assert_eq!(act!(m.observe_ack(receipt)), Ok(true));
            }
            _ => { assert!(act!(m.write(t, Some(Stop::WriteFailed))).is_err()); }
        }
        if matches!(cut, 2 | 3) { assert_eq!(m.held(1), Some(579)); }
        let before = m.snapshot();
        m.book.clock.sample = sample(31 * DAY, 10);
        assert!(act!(m.submit_reservation(other)).is_err());
        assert_eq!(before, m.snapshot());
    }
}

#[test]
fn b1_b3_usage_is_not_a_refund_and_cap_excess_is_independent() {
    let token_only = Usage { input: 129, output: 0, total_tokens: 129, ..HIGH };
    for (input, estimate, exceeded, held) in [
        (LOW, 145, false, 579), (HIGH, 600, true, 600), (token_only, 129, true, 579),
    ] {
        let mut m = reserved(MAX);
        let t = act!(m.submit_usage(R, 2, Some(input))).unwrap();
        assert_eq!(m.view.high[&1], estimate);
        assert_eq!(act!(m.submit_usage(R, 2, Some(input))), Ok(t));
        let row = publish(&mut m, t);
        let before = m.snapshot();
        assert_eq!(act!(m.submit_usage(R, 2, Some(input))), Ok(t));
        assert_eq!(act!(m.write(t, None)), Ok(row));
        assert_eq!(act!(m.observe_ack(row)), Ok(false));
        assert_eq!(m.snapshot(), before);
        let u = m.journal.usage(1).unwrap();
        assert_eq!((u.estimate, u.exceeded), (estimate, exceeded));
        assert!(m.journal.adjustment(1).is_none());
        assert_eq!((row.original.amount, row.after, m.held(1)), (579, held, Some(held)));
        assert_eq!(row.after - row.before, if estimate == 600 { 21 } else { 0 });
        blocked(&mut m);
    }
}

#[test]
fn b3_c4_exceeded_survives_final_adjustment() {
    let token_only = Usage { input: 129, output: 0, total_tokens: 129, ..HIGH };
    for (input, estimate, held) in [(token_only, 129, 579), (HIGH, 600, 600)] {
        let mut m = reserved(MAX);
        let original = m.book.observe(1).unwrap();
        let usage = act!(m.submit_usage(R, 2, Some(input))).unwrap();
        let reported = publish(&mut m, usage);
        let report = m.journal.usage(1).unwrap();
        assert_eq!((report.estimate, report.exceeded, m.held(1)), (estimate, true, Some(held)));

        // The cap blocks new work, not evidence for the existing attempt.
        let proof = evidence(&mut m, 3, 150);
        let adjustment = act!(m.submit_adjustment(proof)).unwrap();
        let billed = act!(m.write(adjustment, None)).unwrap();
        assert_eq!((billed.before, billed.after, m.held(1)), (held, 150, Some(held)));
        assert_eq!(act!(m.submit_usage(R, 2, Some(input))), Ok(usage));
        assert_eq!(act!(m.observe_ack(reported)), Ok(false));
        assert_eq!(m.view.pending, Some(adjustment));
        assert_eq!(act!(m.observe_ack(billed)), Ok(true));

        assert!(m.view.pending.is_none() && !m.book.accounts.outstanding());
        assert!(m.safety().is_ok());
        assert_eq!(m.held(1), Some(150));
        assert_eq!(m.book.accounts.days[&(1, 0)], 150);
        assert_eq!(m.book.accounts.months[&(1, 1)], 150);
        let settled = m.snapshot();
        assert_eq!(act!(m.submit_reservation(NEXT)), Err(Error::CapExceeded));
        assert!(!act!(m.confirmed_reservation(R)));

        assert_eq!(act!(m.submit_usage(R, 2, Some(input))), Ok(usage));
        for row in [reported, billed] {
            assert_eq!(act!(m.write(row.ticket, None)), Ok(row));
            assert_eq!(act!(m.observe_ack(row)), Ok(false));
        }
        for (now, scope) in [(sample(0, 0), 1), (sample(DAY, 10), 1),
            (sample(31 * DAY, 20), 1), (sample(31 * DAY, 20), 2)] {
            m.book.clock.sample = now;
            assert_eq!(act!(m.submit_reservation(Request { scope, ..NEXT })), Err(Error::CapExceeded));
            assert!(m.view.pending.is_none());
            assert_eq!(m.snapshot(), settled);
        }
        assert_eq!(m.book.observe(1), Some(original));
        assert_eq!(m.journal.usage(1), Some(report));
        assert_eq!(m.journal.adjustment(1), Some(&billed));
        assert_eq!(m.held(1), Some(150));

        let restored = restart(m);
        assert_eq!(restored.journal.usage(1), Some(report));
        assert_eq!(restored.check_caps(), Err(Error::CapExceeded));
        assert_eq!(restored.view.stop, Some(Stop::Recovery));
    }
}

#[test]
fn b2_missing_inconsistent_conflicting_or_disconnected() {
    for cut in 0..5 {
        let mut m = if cut == 2 { reported(MAX) } else { reserved(MAX) };
        let before = m.snapshot();
        match cut {
            0 => assert_eq!(act!(m.submit_usage(R, 2, None)), Err(Error::UnknownUsage)),
            1 => assert_eq!(act!(m.submit_usage(R, 2, Some(Usage { total_tokens: 0, ..LOW }))),
                Err(Error::UnknownUsage)),
            2 => assert_eq!(act!(m.submit_usage(R, 2, Some(HIGH))), Err(Error::Conflict)),
            3 => act!(m.disconnected(R)).unwrap(),
            _ => {
                // An inconsistent immutable quote must not become a new estimate.
                m.book.catalog.prices.0.get_mut(&(1, 1, 1)).unwrap().0.output = Some(Rate::new(2, 1).unwrap());
                assert_eq!(act!(m.submit_usage(R, 2, Some(LOW))), Err(Error::UnknownUsage));
            }
        }
        assert!(m.safety().is_err());
        assert_eq!(m.snapshot(), before);
        assert_eq!(m.held(1), Some(if cut == 2 { 600 } else { 579 }));
        assert_eq!(m.journal.usage(1).map(|u| u.estimate), (cut == 2).then_some(145));
        blocked(&mut m);
    }
}

#[test]
fn b6_commit_period_and_historical_price_survive_rollover() {
    let mut m = fixture(MAX);
    m.book.clock.sample = sample(31 * DAY - 1, 9);
    let t = act!(m.submit_reservation(R)).unwrap();
    m.book.clock.sample = sample(31 * DAY, 10);
    let receipt = act!(m.write(t, None)).unwrap();
    let r = receipt.original;
    assert_eq!((r.day, r.month, r.epoch, r.window), (31, 2, 1, 1));
    m.book.clock.sample = sample(60 * DAY, 20);
    m.book.catalog.selected.insert((1, 1), Versions { price: 2, ..R.versions });
    m.book.catalog.prices.0.get_mut(&(1, 1, 1)).unwrap().1 = 60 * DAY;
    assert_eq!(act!(m.observe_ack(receipt)), Ok(true));
    assert!(!act!(m.confirmed_reservation(R)));
    let usage = act!(m.submit_usage(R, 2, Some(HIGH))).unwrap();
    publish(&mut m, usage);
    assert_eq!(m.book.accounts.days, BTreeMap::from([((1, 31), 600)]));
    assert_eq!(m.book.accounts.months, BTreeMap::from([((1, 2), 600)]));
    assert!(act!(m.submit_reservation(Request { scope: 2, ..NEXT })).is_err());
    let proof = evidence(&mut m, 3, 150);
    let adjustment = act!(m.submit_adjustment(proof)).unwrap();
    publish(&mut m, adjustment);
    assert_eq!(m.book.accounts.days[&(1, 31)], 150);
    assert_eq!(m.book.accounts.months[&(1, 2)], 150);
    assert_eq!(m.book.accounts.traffic[&(1, 1, 1)], Traffic { requests: 1, input: 128, output: 64 });
}

fn restart(m: Lifecycle) -> Lifecycle {
    let witness = m.snapshot();
    let image = m.snapshot();
    drop(m);
    let mut new = Lifecycle::restore(Some(image), &witness, replacement()).unwrap();
    assert_eq!(new.view.stop, Some(Stop::Recovery));
    assert!(new.view.pending.is_none() && new.view.acknowledged.is_empty());
    assert!(new.view.high.is_empty() && new.authority.writer.is_none());
    assert_eq!(new.book.accounts, witness.accounts);
    assert_eq!(new.book.issued, witness.issued);
    assert_eq!(new.journal, witness.journal);
    audit(&new);
    // A valid new-generation ID must still fail at the recovery guard.
    let id = new.book.issue().unwrap();
    assert_eq!(id, witness.last_id + 1);
    let req = Request { attempt: id, operation: id, owner: new.book.owner, ..R };
    assert_eq!(act!(new.submit_reservation(req)), Err(Error::Stopped(Stop::Recovery)));
    new
}

#[test]
fn b7_b8_observed_high_vs_committed_high_on_owner_loss() {
    for committed in [false, true] {
        let mut m = reserved(MAX);
        let t = act!(m.submit_usage(R, 2, Some(HIGH))).unwrap();
        if committed {
            let row = act!(m.write(t, None)).unwrap();
            assert_eq!(row.after - row.before, 21);
            act!(m.stop(t, Stop::Uncertain)).unwrap();
        } else {
            assert_eq!(act!(m.write(t, Some(Stop::WriteFailed))), Err(Error::Stopped(Stop::WriteFailed)));
        }
        assert_eq!(m.held(1), Some(600));
        assert_eq!(m.view.high[&1], 600);
        assert!(!m.view.acknowledged.contains(&2));
        blocked(&mut m);
        let new = restart(m);
        let stored = if committed { 600 } else { 579 };
        assert_eq!(new.book.accounts.days[&(1, 0)], stored);
        assert_eq!(new.held(1), Some(stored));
        assert_eq!(new.journal.usage(1).map(|u| u.estimate), committed.then_some(600));
        assert_eq!(new.journal.usage(1).map(|u| u.exceeded), committed.then_some(true));
        assert_eq!(new.book.observe(1).unwrap().amount, 579);
    }
}

#[test]
fn c1_adjustment_needs_independent_authority_at_both_boundaries() {
    for cut in 0..9 {
        let mut m = reported(MAX);
        let mut proof = evidence(&mut m, 3, 150);
        match cut {
            0 => m.authority.writer = None,
            1 => proof.reference += 1,
            2 => proof.request.versions.budget += 1,
            3 => proof.billed = 0,
            4 => proof.prior -= 1,
            5 => proof.request.owner.generation += 1,
            6 => proof.operation += 1,
            _ => (),
        }
        if cut < 7 {
            assert!(act!(m.submit_adjustment(proof)).is_err());
        } else {
            let t = act!(m.submit_adjustment(proof)).unwrap();
            if cut == 7 {
                m.authority.evidence.clear();
                assert_eq!(act!(m.write(t, None)), Err(Error::Invalid));
            } else {
                assert_eq!(act!(m.write(t, Some(Stop::WriteFailed))), Err(Error::Stopped(Stop::WriteFailed)));
            }
        }
        assert!(m.journal.adjustment(1).is_none());
        assert_eq!(m.held(1), Some(579));
        assert_eq!(m.journal.revision, 2);
        blocked(&mut m);
    }
}

#[test]
fn c2_unobserved_reduction_is_not_capacity() {
    for lost in [false, true] {
        let mut m = reported(729);
        let p = evidence(&mut m, 3, 150);
        let t = act!(m.submit_adjustment(p)).unwrap();
        let row = act!(m.write(t, None)).unwrap();
        assert_eq!(row.before - row.after, 429);
        if lost { act!(m.stop(t, Stop::Uncertain)).unwrap(); }
        assert_eq!(m.book.accounts.days[&(1, 0)], 150);
        assert_eq!(m.held(1), Some(579));
        assert!(!m.book.accounts.outstanding());
        assert!(act!(m.submit_reservation(NEXT)).is_err());
        assert_eq!(m.view.pending, Some(t));
        assert_eq!(m.journal.revision, 3);
        if lost {
            assert_eq!(act!(m.observe_ack(row)), Ok(true));
            assert_eq!(m.held(1), Some(150));
            blocked(&mut m);
        }
    }
}

#[test]
fn c3_single_final_proof_and_occupied_identifiers() {
    let mut m = adjusted(MAX);
    let row = m.journal.entries[&3];
    let Action::Final(proof) = row.ticket.action else { panic!() };
    let before = m.snapshot();
    assert_eq!(act!(m.submit_adjustment(proof)), Ok(row.ticket));
    assert_eq!(act!(m.write(row.ticket, None)), Ok(row));
    assert_eq!(act!(m.observe_ack(row)), Ok(false));
    let reused = evidence(&mut m, 5, 150);
    assert!(act!(m.submit_adjustment(reused)).is_err());
    let second = Proof { reference: 72, ..reused };
    m.authority.evidence.insert(72, second);
    assert!(act!(m.submit_adjustment(second)).is_err());
    for op in 1..=3 {
        assert!(act!(m.submit_reservation(Request { operation: op, ..NEXT })).is_err());
    }
    assert!(act!(m.submit_reservation(Request { operation: 5, ..R })).is_err());
    assert_eq!(m.snapshot(), before);
    assert_eq!((m.book.observe(1).unwrap().amount, m.journal.usage(1).unwrap().estimate, m.held(1)),
        (579, 145, Some(150)));
}

#[test]
fn c4_daily_budget_uses_confirmed_adjustment_only() {
    for day in [728, 729] {
        let mut m = adjusted(day);
        assert!(!m.journal.usage(1).unwrap().exceeded);
        let t = act!(m.submit_reservation(NEXT)).unwrap();
        let before = m.snapshot();
        if day == 728 {
            assert_eq!(act!(m.write(t, None)), Err(Error::Refused(Reason::Limit(Limit::Day))));
            assert_eq!(act!(m.submit_reservation(NEXT)), Ok(t));
            assert_eq!(act!(m.write(t, None)), Err(Error::Invalid));
            assert!(act!(m.submit_reservation(Request { operation: 5, ..NEXT })).is_err());
            assert_eq!(m.snapshot(), before);
            assert_eq!(m.view.stop, None);
        } else {
            let row = publish(&mut m, t);
            assert_eq!((row.original.sequence, t.sequence), (2, 4));
            assert_eq!(m.book.accounts.days[&(1, 0)], 729);
            assert_eq!(m.book.accounts.records.len(), 2);
            blocked(&mut m);
        }
    }
}

#[test]
fn c5_c6_late_conflict_or_old_ack_never_releases_another_operation() {
    for another in [false, true] {
        let mut m = adjusted(MAX);
        if another { act!(m.submit_reservation(NEXT)).unwrap(); }
        let before = m.snapshot();
        let pending = m.view.pending;
        let old = m.journal.entries[&2];
        assert_eq!(act!(m.submit_usage(R, 2, Some(LOW))), Ok(old.ticket));
        assert_eq!(act!(m.observe_ack(old)), Ok(false));
        assert_eq!(m.held(1), Some(150));
        assert!(m.view.conflicts.is_empty());
        assert_eq!(act!(m.submit_usage(R, 2, Some(HIGH))), Err(Error::Conflict));
        for op in [2, 3] {
            let row = m.journal.entries[&op];
            assert_eq!(act!(m.write(row.ticket, None)), Ok(row));
            assert_eq!(act!(m.observe_ack(row)), Ok(false));
            assert_eq!(m.view.pending, pending);
        }
        assert_eq!(m.snapshot(), before);
        let row = m.journal.adjustment(1).unwrap();
        assert_eq!((row.after, row.before - row.after), (150, 429));
        assert_eq!(m.journal.usage(1).unwrap().estimate, 145);
        assert_eq!((m.view.conflicts[&1].estimate, m.held(1)), (600, Some(600)));
        if let Some(t) = pending { assert_eq!(act!(m.write(t, None)), Err(Error::Conflict)); }
        blocked(&mut m);
    }
}

#[test]
fn c6_old_evidence_cannot_consume_a_valid_new_ticket() {
    let mut m = adjusted(MAX);
    let t = act!(m.submit_reservation(NEXT)).unwrap();
    let new = act!(m.write(t, None)).unwrap();
    for op in [2, 3] {
        let old = m.journal.entries[&op];
        assert_eq!(act!(m.observe_ack(old)), Ok(false));
        assert_eq!(m.view.pending, Some(t));
    }
    assert_eq!(act!(m.observe_ack(new)), Ok(true));
    assert_eq!(m.held(4), Some(579));
}

#[test]
fn c7_all_three_crash_cuts_for_each_operation() {
    for kind in 0..3 {
        for cut in 0..3 {
            let mut m = match kind { 0 => fixture(MAX), 1 => reserved(MAX), _ => reported(MAX) };
            let t = match kind {
                0 => act!(m.submit_reservation(R)).unwrap(),
                1 => act!(m.submit_usage(R, 2, Some(LOW))).unwrap(),
                _ => {
                    let p = evidence(&mut m, 3, 150);
                    act!(m.submit_adjustment(p)).unwrap()
                }
            };
            let row = (cut > 0).then(|| act!(m.write(t, None)).unwrap());
            if cut == 2 { assert_eq!(act!(m.observe_ack(row.unwrap())), Ok(true)); }
            let mut new = restart(m);
            let before = new.snapshot();
            assert_eq!(new.journal.revision, kind + u64::from(cut > 0));
            assert_eq!(act!(new.write(t, None)), Err(Error::Refused(Reason::StaleOwner)));
            for old in before.journal.entries.values() {
                assert_eq!(act!(new.observe_ack(*old)), Err(Error::Invalid));
            }
            assert!(!act!(new.confirmed_reservation(R)));
            assert_eq!(new.snapshot(), before);
        }
    }
}

#[test]
fn c8_quarantine_invalid_images_and_separate_retention_domains() {
    let m = reported(MAX);
    let witness = m.snapshot();
    for fault in 0..8 {
        let mut image = m.snapshot();
        let mut fresh = replacement();
        match fault {
            0 => image.schema = 0,
            1 => image.accounts.days.clear(),
            2 => image = reserved(MAX).snapshot(),
            3 => image.last_id -= 1,
            4 => fresh.owner.generation += 1,
            5 => fresh.clock.sample.epoch = 1,
            6 => image.journal.entries.clear(),
            _ => (),
        }
        let input = (fault != 7).then_some(image);
        assert!(matches!(Lifecycle::restore(input, &witness, fresh), Err(Error::Quarantined)));
    }

    // Expire only the two synthetic retention domains, leaving an active
    // revocation in the driver and the actual accounting history in its owner.
    let (mut d, t) = Driver::queued();
    let row = d.commit(t);
    d.ack(0, row);
    d.cancel(true);
    let before = d.cost.snapshot();
    let mut conversations = BTreeSet::from([d.binding.0.run_id]);
    let mut log_expiries = vec![10, 15];
    assert!(conversations.remove(&d.binding.0.run_id));
    d.tick(15);
    log_expiries.retain(|expiry| *expiry > d.host.now_ms());
    assert!(conversations.is_empty() && log_expiries.is_empty());
    assert!(d.revoked && d.approval.is_none());
    assert_eq!(d.cost.snapshot(), before);
    assert!(!d.dispatch(15));
    assert_eq!(d.cost.held(1), Some(579));
    blocked(&mut d.cost);
}

#[test]
fn late_first_usage_during_finalization_and_clock_faults_on_replay() {
    let mut m = reserved(MAX);
    let p = evidence(&mut m, 3, 150);
    let t = act!(m.submit_adjustment(p)).unwrap();
    assert_eq!(act!(m.submit_usage(R, 2, Some(HIGH))), Err(Error::Conflict));
    assert_eq!(act!(m.write(t, None)), Err(Error::Conflict));
    assert_eq!(m.held(1), Some(600));
    assert!(m.journal.adjustment(1).is_none());
    blocked(&mut m);

    for ack in [true, false] {
        let mut m = adjusted(MAX);
        let row = m.journal.entries[&3];
        m.book.clock.sample.continuous = false;
        if ack {
            assert_eq!(act!(m.observe_ack(row)), Ok(false));
        } else {
            assert_eq!(act!(m.write(row.ticket, None)), Ok(row));
        }
        assert_eq!(m.book.locked, Some(Lock::Clock));
        m.book.clock.sample.continuous = true;
        blocked(&mut m);
    }
}

#[test]
fn writer_policy_clock_and_counter_faults_fail_before_publication() {
    for fault in 0..5 {
        let mut m = fixture(MAX);
        let t = act!(m.submit_reservation(R)).unwrap();
        match fault {
            0 => m.book.owner.generation += 1,
            1 => m.book.clock.sample.continuous = false,
            2 => m.book.catalog.prices.0.get_mut(&(1, 1, 1)).unwrap().1 = 0,
            3 => m.book.catalog.selected.clear(),
            _ => m.book.catalog.prices.0.get_mut(&(1, 1, 1)).unwrap().0.output = Some(Rate::new(5, 1).unwrap()),
        }
        assert!(act!(m.write(t, None)).is_err());
        assert!(m.journal.entries.is_empty());
        assert_eq!(m.book.accounts, Accounts::default());
    }
    let mut m = fixture(MAX);
    m.journal.last_ticket = u64::MAX;
    assert_eq!(act!(m.submit_reservation(R)), Err(Reason::Locked(Lock::Sequence).into()));
    blocked(&mut m);
    let mut m = fixture(MAX);
    m.book.last_id = u64::MAX;
    assert_eq!(m.book.issue(), Err(Reason::Locked(Lock::Id)));
    audit(&m);
    blocked(&mut m);
}

#[test]
fn aggregate_overflow_preserves_upward_observation_and_existing_rows() {
    let mut m = reported(MAX);
    let p = evidence(&mut m, 3, MAX - 579);
    let t = act!(m.submit_adjustment(p)).unwrap();
    publish(&mut m, t);
    let next = act!(m.submit_reservation(NEXT)).unwrap();
    publish(&mut m, next);
    let before = m.snapshot();
    assert_eq!(act!(m.submit_usage(NEXT, 5, Some(HIGH))), Err(Reason::Locked(Lock::Aggregate).into()));
    assert_eq!(m.snapshot(), before);
    assert_eq!(m.book.accounts.days[&(1, 0)], MAX);
    assert_eq!(m.held(4), Some(600));
    blocked(&mut m);
}

// One real library Host. The local approval and abort signal are synthetic.
// No credential, reader, adapter or Runtime process is constructed.
struct Driver {
    host: Host,
    session: UiSession,
    binding: (Identity, Request),
    approval: Option<(Identity, Request)>,
    revoked: bool,
    abort: bool,
    policy_valid: bool,
    cost: Lifecycle,
}

fn attached() -> (Host, UiSession) {
    let policy = Policy {
        max_input_bytes: 32, max_delta_bytes: 8, max_output_bytes: 32,
        max_deltas: 8, max_queue_frames: 2, max_queue_bytes: 16,
        run_ms: 1000, idle_ms: 100, cleanup_ms: 50,
        rate_window_ms: 1000, max_starts_per_window: 100, synthetic_budget: 100,
    };
    let mut h = Host::new("offline", policy).unwrap();
    h.advance_to(0).unwrap();
    let session = h.attach("offline", 0, true).unwrap();
    (h, session)
}

fn start(host: &mut Host, session: &UiSession, m: &mut Lifecycle) -> Result<(Identity, Ticket), ErrorCode> {
    host.advance_to(0)?;
    let id = host.start(Start { session: session.clone(), request_id: 1, text: "질문".into() })?;
    let ticket = act!(m.submit_reservation(R)).unwrap();
    Ok((id, ticket))
}

impl Driver {
    fn queued() -> (Self, Ticket) {
        let (mut host, session) = attached();
        let mut cost = fixture(MAX);
        let (id, ticket) = start(&mut host, &session, &mut cost).unwrap();
        let binding = (id, ticket.request);
        let d = Self {
            host, session, approval: Some(binding.clone()), binding, cost,
            revoked: false, abort: false, policy_valid: true,
        };
        d.expect(State::Queued, Cleanup::NotRequired, None, "", 0);
        (d, ticket)
    }

    fn running() -> (Self, Ticket) {
        let (mut d, t) = Self::queued();
        let row = d.commit(t);
        d.ack(0, row);
        assert!(d.dispatch(0));
        d.frame(1, AdapterPayload::TextDelta("안녕".into())).unwrap();
        let m = &mut d.cost;
        let u = act!(m.submit_usage(R, 2, Some(LOW))).unwrap();
        d.expect(State::Running, Cleanup::Pending, None, "안녕", 1);
        (d, u)
    }

    fn tick(&mut self, now: u64) {
        self.host.advance_to(now).unwrap();
        let v = self.host.current().unwrap();
        if v.state == State::Failed && v.cleanup != Cleanup::NotRequired { self.abort = true; }
        self.check();
    }

    fn check(&self) {
        audit(&self.cost);
        let view = self.host.current().unwrap();
        let events = self.host.events();
        let terminal = events.iter().filter(|e| matches!(e.payload,
            Payload::RunFailed(_) | Payload::RunSucceeded | Payload::RunCancelled { .. })).count();
        assert_eq!(terminal, usize::from(view.state.terminal()));
        assert_eq!(usize::from(view.terminal_count), terminal);
        assert_eq!(events.len(), view.last_seq as usize);
        for (i, event) in events.iter().enumerate() {
            assert_eq!(event.seq as usize, i + 1);
            assert_eq!(event.identity, view.identity);
        }
    }

    fn expect(&self, state: State, cleanup: Cleanup, error: Option<ErrorCode>, text: &str, starts: usize) {
        self.check();
        let v = self.host.current().unwrap();
        assert_eq!((v.state, v.cleanup, v.error.as_ref().map(|e| e.code)), (state, cleanup, error));
        assert_eq!(v.text, text);
        assert_eq!(self.host.events().iter().filter(|e| matches!(e.payload, Payload::RunStarted)).count(), starts);
    }

    fn commit(&mut self, t: Ticket) -> Receipt {
        let before = self.host.inspect();
        let m = &mut self.cost;
        let row = act!(m.write(t, None)).unwrap();
        assert_eq!(self.host.inspect(), before);
        row
    }

    fn ack(&mut self, now: u64, receipt: Receipt) {
        self.tick(now);
        let before = self.host.inspect();
        let m = &mut self.cost;
        assert_eq!(act!(m.observe_ack(receipt)), Ok(true));
        assert_eq!(self.host.inspect(), before);
        self.check();
    }

    fn dispatch(&mut self, now: u64) -> bool {
        self.tick(now);
        let (id, req) = &self.binding;
        let view = self.host.current().unwrap();
        if view.state != State::Queued || &view.identity != id || self.revoked { return false; }
        let m = &mut self.cost;
        if !self.policy_valid || self.approval.as_ref() != Some(&self.binding)
            || m.safety().is_err()
        {
            self.cancel(false);
            return false;
        }
        if m.view.pending.is_some() { return false; }
        if !act!(m.confirmed_reservation(*req)) {
            self.cancel(false);
            return false;
        }
        self.approval = None;
        self.host.advance_to(now).unwrap();
        self.host.dispatch(id).unwrap();
        self.check();
        true
    }

    fn cancel(&mut self, revoke: bool) {
        self.tick(self.host.now_ms());
        self.revoked |= revoke;
        self.approval = None;
        if self.host.current().unwrap().state == State::Running { self.abort = true; }
        self.host.cancel(&self.session, &self.binding.0).unwrap();
        self.check();
    }

    fn release(&mut self, now: u64, part: CleanupPart) {
        self.tick(now);
        assert!(self.abort);
        self.host.release(&self.binding.0, part, true).unwrap();
        self.check();
    }

    fn frame(&mut self, seq: u32, payload: AdapterPayload) -> Result<(), ErrorCode> {
        self.tick(self.host.now_ms());
        let result = self.host.ingest(Frame {
            identity: self.binding.0.clone(), source_seq: seq, payload,
        });
        self.check();
        result
    }

    fn reject_late(&mut self) {
        let events = self.host.events().to_vec();
        for payload in [AdapterPayload::TextDelta("늦음".into()), AdapterPayload::Completed] {
            assert_eq!(self.frame(2, payload), Err(ErrorCode::AlreadyTerminal));
        }
        assert_eq!(self.host.events(), events);
    }
}

#[test]
fn a1_stale_session_produces_no_attempt() {
    let (mut h, mut session) = attached();
    let mut m = fixture(MAX);
    session.ui_context_epoch += 1;
    assert_eq!(start(&mut h, &session, &mut m), Err(ErrorCode::StaleSession));
    assert!(h.current().is_none() && h.events().is_empty());
    assert_eq!(m.journal, Journal::default());
    audit(&m);
}

#[test]
fn a2_a8_ack_is_not_dispatch_and_exact_deadline_wins() {
    for when in [999, 1000] {
        let (mut d, t) = Driver::queued();
        blocked(&mut d.cost);
        assert!(!d.dispatch(1));
        let row = d.commit(t);
        assert!(!d.dispatch(2));
        d.ack(when, row);
        if when == 999 {
            d.expect(State::Queued, Cleanup::NotRequired, None, "", 0);
            assert!(d.dispatch(when));
            assert!(!d.dispatch(when));
            d.expect(State::Running, Cleanup::Pending, None, "", 1);
        } else {
            assert!(!d.dispatch(when));
            d.expect(State::Failed, Cleanup::NotRequired, Some(ErrorCode::RunTimeout), "", 0);
        }
        assert_eq!(d.cost.held(1), Some(579));
        blocked(&mut d.cost);
    }
}

#[test]
fn a3_a4_failed_write_or_lost_ack_driver_cancels() {
    for committed in [false, true] {
        let (mut d, t) = Driver::queued();
        let m = &mut d.cost;
        if committed {
            act!(m.write(t, None)).unwrap();
            act!(m.stop(t, Stop::Uncertain)).unwrap();
            assert_eq!(m.held(1), Some(579));
        } else {
            assert_eq!(act!(m.write(t, Some(Stop::WriteFailed))), Err(Error::Stopped(Stop::WriteFailed)));
            assert_eq!(m.book.accounts, Accounts::default());
            assert!(m.journal.entries.is_empty() && m.held(1).is_none());
        }
        d.expect(State::Queued, Cleanup::NotRequired, None, "", 0);
        d.cancel(false);
        let m = &mut d.cost;
        let before = m.snapshot();
        assert_eq!(act!(m.submit_reservation(R)), Ok(t));
        assert_eq!(m.snapshot(), before);
        blocked(m);
        assert!(!d.dispatch(10));
        d.expect(State::Cancelled, Cleanup::NotRequired, None, "", 0);
    }
}

#[test]
fn a6_cancel_on_both_sides_of_commit() {
    for cancel_first in [true, false] {
        let (mut d, t) = Driver::queued();
        if cancel_first { d.cancel(false); }
        let row = d.commit(t);
        if !cancel_first { d.cancel(false); }
        d.ack(9, row);
        assert!(!d.dispatch(10));
        d.expect(State::Cancelled, Cleanup::NotRequired, None, "", 0);
        assert_eq!(d.cost.held(1), Some(579));
        blocked(&mut d.cost);
    }
}

#[test]
fn a7_timeout_during_write() {
    let (mut d, t) = Driver::queued();
    d.tick(999);
    d.expect(State::Queued, Cleanup::NotRequired, None, "", 0);
    d.tick(1000);
    d.expect(State::Failed, Cleanup::NotRequired, Some(ErrorCode::RunTimeout), "", 0);
    let row = d.commit(t);
    d.ack(1001, row);
    assert!(!d.dispatch(1001));
    assert_eq!(d.cost.held(1), Some(579));
    d.expect(State::Failed, Cleanup::NotRequired, Some(ErrorCode::RunTimeout), "", 0);
}

#[test]
fn a10_withdrawal_policy_price_and_synthetic_binding_rechecked() {
    for case in 0..5 {
        let (mut d, t) = Driver::queued();
        let row = d.commit(t);
        match case {
            0 => {
                d.cancel(true);
                assert!(d.revoked && d.approval.is_none());
                d.expect(State::Cancelled, Cleanup::NotRequired, None, "", 0);
            }
            1 => d.policy_valid = false,
            2 => d.approval.as_mut().unwrap().0.session_generation += 1,
            3 => d.approval.as_mut().unwrap().1.attempt += 1,
            _ => d.cost.book.catalog.prices.0.get_mut(&(1, 1, 1)).unwrap().1 = 0,
        }
        d.ack(3, row);
        assert!(!d.dispatch(3));
        d.expect(State::Cancelled, Cleanup::NotRequired, None, "", 0);
        assert_eq!(d.cost.held(1), Some(579));
        blocked(&mut d.cost);
    }
}

#[test]
fn b4_partial_survives_revocation_and_delayed_usage_or_failure() {
    for success in [true, false] {
        let (mut d, t) = Driver::running();
        d.cancel(true);
        assert!(d.abort && d.revoked && d.approval.is_none());
        d.reject_late();
        d.release(1, CleanupPart::Adapter);
        d.expect(State::CancelRequested, Cleanup::Pending, None, "안녕", 1);
        d.release(2, CleanupPart::Runtime);
        d.expect(State::Cancelled, Cleanup::Confirmed, None, "안녕", 1);
        if success {
            let row = d.commit(t);
            d.ack(3, row);
        } else {
            let m = &mut d.cost;
            assert_eq!(act!(m.write(t, Some(Stop::WriteFailed))), Err(Error::Stopped(Stop::WriteFailed)));
        }
        assert_eq!(d.cost.journal.usage(1).map(|u| u.estimate), success.then_some(145));
        d.reject_late();
        d.expect(State::Cancelled, Cleanup::Confirmed, None, "안녕", 1);
        assert_eq!(d.cost.held(1), Some(579));
        blocked(&mut d.cost);
    }
}

#[test]
fn b5_b9_late_release_never_replaces_first_failure() {
    for cancel in [false, true] {
        let (mut d, t) = Driver::running();
        let (expiry, code) = if cancel {
            d.cancel(false);
            d.release(0, CleanupPart::Adapter);
            d.expect(State::CancelRequested, Cleanup::Pending, None, "안녕", 1);
            (50, ErrorCode::CleanupUnconfirmed)
        } else {
            d.tick(100);
            d.expect(State::Failed, Cleanup::Pending, Some(ErrorCode::IdleTimeout), "안녕", 1);
            (150, ErrorCode::IdleTimeout)
        };
        d.tick(expiry);
        d.expect(State::Failed, Cleanup::Unconfirmed, Some(code), "안녕", 1);
        let terminal = d.host.events().to_vec();
        if !cancel { d.release(expiry, CleanupPart::Adapter); }
        d.release(expiry, CleanupPart::Runtime);
        let row = d.commit(t);
        d.ack(expiry + 1, row);
        d.reject_late();
        d.expect(State::Failed, Cleanup::Confirmed, Some(code), "안녕", 1);
        assert_eq!(d.host.events(), terminal);
        assert_eq!(d.cost.held(1), Some(579));
        blocked(&mut d.cost);
    }
}

mod recovery_file;
