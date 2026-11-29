use super::*;
use super::super::{ClassPrice, InputClasses, Rate, Usage};

const OWNER: Owner = Owner { instance: 5, generation: 1 };
const V1: Versions = Versions { price: 1, budget: 1, rate: 1 };
const DAY: u64 = 86_400;
const W: Window = Window { origin: 0, width: 10 };
const UNLIMITED: Budget = Budget { request: u128::MAX, day: u128::MAX, month: u128::MAX };
const OPEN: Traffic = Traffic { requests: u64::MAX, input: u128::MAX, output: u128::MAX };

fn price(n: u128, d: u128) -> ClassPrice {
    ClassPrice::Allowed(Rate::new(n, d).unwrap())
}

fn example() -> Prices {
    Prices {
        input: InputClasses {
            uncached: price(1, 1), cached: price(1, 10), write_30m: price(5, 4), write_12h: price(5, 2),
        },
        output: Some(Rate::new(4, 1).unwrap()),
        extras: Some(ExtraCharges::Capped(0)),
    }
}

fn unit_price(n: u128) -> Prices {
    Prices {
        input: InputClasses {
            uncached: price(n, 1), cached: ClassPrice::Excluded,
            write_30m: ClassPrice::Excluded, write_12h: ClassPrice::Excluded,
        },
        output: Some(Rate::new(n, 1).unwrap()),
        extras: Some(ExtraCharges::Excluded),
    }
}

fn sample(utc: u64, tick: u64) -> Sample {
    Sample { utc, tick, epoch: 1, continuous: true }
}

fn fixture(prices: Prices, budget: Budget, limits: Traffic) -> Book {
    let mut catalog = Catalog::default();
    for scope in [1, 2] {
        catalog.selected.insert((scope, 1), V1);
        catalog.prices.insert((scope, 1, 1), prices, u64::MAX).unwrap();
        catalog.budgets.insert((scope, 1), budget, u64::MAX).unwrap();
        catalog.rates.insert((scope, 1), RatePolicy { window: W, limits }, u64::MAX).unwrap();
    }
    let clock = Clock {
        previous: sample(0, 0), sample: sample(0, 0),
        max_utc_step: 60 * DAY, max_tick_step: 100,
    };
    Book {
        owner: OWNER, last_id: 0, issued: BTreeMap::new(),
        accounts: Accounts::default(), locked: None, catalog, clock,
    }
}

fn request(b: &mut Book) -> Request {
    let id = b.issue().unwrap();
    Request {
        attempt: id, operation: id, owner: b.owner, scope: 1, model: 1,
        versions: V1, input: 128, output: 64,
    }
}

// Test driver for the multi-reservation accounting core only. Both entry points
// inspect identities and time in the same exclusive borrow. Production has neither.
fn core(b: &mut Book, r: Request) -> Outcome {
    match b.inspect(r) {
        Ok(Inspection::Existing(old)) => Outcome::Observed(old),
        Ok(Inspection::Vacant(entry)) => entry.reserve(),
        Err(reason) => Outcome::Rejected(reason),
    }
}

fn accepted(outcome: Outcome) -> Record {
    match outcome {
        Outcome::Reserved(r) => r,
        other => panic!("expected a new reservation, got {other:?}"),
    }
}

fn unchanged(b: &mut Book, r: Request, reason: Reason) {
    let before = b.accounts.clone();
    assert_eq!(core(b, r), Outcome::Rejected(reason));
    assert_eq!(b.accounts, before);
}

fn totals(b: &Book, r: Record) -> (usize, u128, u128, u64, u128, u128) {
    let scope = r.request.scope;
    let t = b.accounts.traffic[&(scope, r.epoch, r.window)];
    (b.accounts.records.len(), b.accounts.days[&(scope, r.day)], b.accounts.months[&(scope, r.month)],
        t.requests, t.input, t.output)
}

#[test]
fn all_six_exact_limits_commit_together() {
    let budget = Budget { request: 579, day: 579, month: 579 };
    let mut b = fixture(example(), budget, Traffic { requests: 1, input: 128, output: 64 });
    let a = request(&mut b);
    let r = accepted(b.reserve(a));
    assert_eq!((r.amount, r.extra_cap, r.sequence), (579, 0, 1));
    assert_eq!(totals(&b, r), (1, 579, 579, 1, 128, 64));
    assert_eq!(b.accounts.operations[&(OWNER, a.operation)], a.attempt);
}

#[test]
fn core_adds_two_reservations_to_the_same_buckets() {
    let mut b = fixture(example(), UNLIMITED, OPEN);
    let a = request(&mut b);
    let c = request(&mut b);
    accepted(core(&mut b, a));
    let r = accepted(core(&mut b, c));
    assert_eq!(r.sequence, 2);
    assert_eq!(totals(&b, r), (2, 1158, 1158, 2, 256, 128));
}

#[test]
fn each_limit_and_combined_limits_reject_without_partial_changes() {
    for (budget, traffic, reason) in [
        (Budget { request: 578, ..UNLIMITED }, OPEN, Limit::Request),
        (Budget { day: 578, ..UNLIMITED }, OPEN, Limit::Day),
        (Budget { month: 578, ..UNLIMITED }, OPEN, Limit::Month),
        (UNLIMITED, Traffic { requests: 0, ..OPEN }, Limit::Requests),
        (UNLIMITED, Traffic { input: 127, ..OPEN }, Limit::Input),
        (UNLIMITED, Traffic { output: 63, ..OPEN }, Limit::Output),
        (Budget { request: 578, day: 578, month: 578 }, Traffic::default(), Limit::Request),
    ] {
        let mut b = fixture(example(), budget, traffic);
        let a = request(&mut b);
        unchanged(&mut b, a, Reason::Limit(reason));
        assert_eq!(b.locked, None);
    }
}

#[test]
fn contention_rechecks_remaining_budget_in_both_orders() {
    for reverse in [false, true] {
        let mut b = fixture(example(), Budget { day: 579, ..UNLIMITED }, OPEN);
        let mut pair = [request(&mut b), request(&mut b)];
        if reverse { pair.reverse(); }
        accepted(core(&mut b, pair[0]));
        unchanged(&mut b, pair[1], Reason::Limit(Limit::Day));
        assert_eq!(b.observe(pair[1].attempt), None);
    }
}

#[test]
fn replay_across_month_and_policy_expiration_keeps_original_view() {
    let mut b = fixture(example(), UNLIMITED, OPEN);
    let v2 = Versions { price: 2, ..V1 };
    b.catalog.prices.insert((1, 1, 2), example(), 31 * DAY).unwrap();
    b.catalog.selected.insert((1, 1), v2);
    b.clock.sample = sample(31 * DAY - 1, 9);
    let a = Request { versions: v2, ..request(&mut b) };
    let old = accepted(b.reserve(a));
    let before = b.accounts.clone();
    assert_eq!(b.reserve(a), Outcome::Observed(old));
    b.clock.sample = sample(31 * DAY, 10);
    let c = Request { versions: v2, ..request(&mut b) };
    unchanged(&mut b, c, Reason::Expired);
    assert_eq!(b.reserve(a), Outcome::Observed(old));
    b.catalog.selected.insert((1, 1), V1);
    assert_eq!(b.reserve(a), Outcome::Observed(old));
    assert_eq!(b.accounts, before);
    assert_eq!((old.day, old.month, old.window), (30, 1, 0));
}

#[test]
fn every_immutable_field_and_owner_is_validated_on_replay() {
    let mut b = fixture(example(), UNLIMITED, OPEN);
    let a = request(&mut b);
    let c = request(&mut b);
    accepted(core(&mut b, a));
    for changed in [
        Request { scope: 2, ..a }, Request { model: 2, ..a }, Request { input: 127, ..a },
        Request { output: 63, ..a }, Request { operation: c.operation, ..a },
        Request { versions: Versions { price: 2, ..V1 }, ..a },
        Request { versions: Versions { budget: 2, ..V1 }, ..a },
        Request { versions: Versions { rate: 2, ..V1 }, ..a },
    ] {
        unchanged(&mut b, changed, Reason::BindingConflict);
    }
    for owner in [Owner { instance: 6, ..OWNER }, Owner { generation: 2, ..OWNER }] {
        unchanged(&mut b, Request { owner, ..a }, Reason::StaleOwner);
    }
    unchanged(&mut b, Request { operation: a.operation, ..c }, Reason::OperationUsed);
    assert_eq!(b.locked, None);
}

#[test]
fn zero_unissued_and_previous_generation_ids_cannot_create_records() {
    let mut b = fixture(example(), UNLIMITED, OPEN);
    let a = request(&mut b);
    for invalid in [0, 17] {
        unchanged(&mut b, Request { attempt: invalid, ..a }, Reason::InvalidId);
        unchanged(&mut b, Request { operation: invalid, ..a }, Reason::InvalidId);
    }
    let old = accepted(core(&mut b, a));
    let unused = request(&mut b);
    b.owner.generation += 1;
    let fresh = request(&mut b);
    assert!(fresh.attempt > unused.attempt);
    unchanged(&mut b, Request { attempt: a.attempt, ..fresh }, Reason::BindingConflict);
    unchanged(&mut b, Request { operation: unused.operation, ..fresh }, Reason::InvalidId);
    unchanged(&mut b, Request { attempt: unused.attempt, ..fresh }, Reason::InvalidId);
    unchanged(&mut b, a, Reason::StaleOwner);
    assert_eq!(b.observe(a.attempt), Some(old));
}

#[test]
fn past_attempts_remain_occupied_independently_of_host_history() {
    let mut b = fixture(example(), UNLIMITED, OPEN);
    let a = request(&mut b);
    let c = request(&mut b);
    let u = request(&mut b);
    // Seed separate historical records. Host outcome is external evidence only:
    // none of these views has a method that can release or reissue an attempt.
    let cancelled = accepted(core(&mut b, a));
    let terminal = accepted(core(&mut b, Request { scope: 2, ..c }));
    let unresolved = accepted(core(&mut b, Request { input: 0, ..u }));
    let historical_accounts = b.accounts.clone();
    for archived in [cancelled, terminal, unresolved] {
        let original = archived.request;
        assert_eq!(b.observe(original.attempt), Some(archived));
        assert_eq!(b.reserve(original), Outcome::Observed(archived));
        unchanged(&mut b, Request { scope: 3 - original.scope, ..original }, Reason::BindingConflict);
    }
    let fresh = request(&mut b);
    assert_eq!(b.reserve(fresh), Outcome::Rejected(Reason::Outstanding));
    assert_eq!(b.accounts, historical_accounts);
}

#[test]
fn policy_versions_are_write_once_in_their_own_domains() {
    let mut b = fixture(example(), UNLIMITED, OPEN);
    for prices in [unit_price(0), Prices { extras: Some(ExtraCharges::Capped(50)), ..example() }] {
        assert_eq!(b.catalog.prices.insert((1, 1, 1), prices, 5), Err(Reason::VersionExists));
    }
    assert_eq!(b.catalog.budgets.insert((1, 1), Budget { day: 0, ..UNLIMITED }, 5), Err(Reason::VersionExists));
    assert_eq!(b.catalog.rates.insert((1, 1), RatePolicy { window: W, limits: Traffic::default() }, 5),
        Err(Reason::VersionExists));
    let a = request(&mut b);
    assert_eq!(accepted(b.reserve(a)).amount, 579);
}

#[test]
fn version_changes_share_existing_scope_totals_other_scopes_are_independent() {
    let mut b = fixture(example(), UNLIMITED, OPEN);
    let a = request(&mut b);
    let first = accepted(core(&mut b, a));
    let v2 = Versions { price: 2, budget: 2, rate: 2 };
    b.catalog.prices.insert((1, 1, 2), example(), u64::MAX).unwrap();
    b.catalog.budgets.insert((1, 2), Budget { day: 579, ..UNLIMITED }, u64::MAX).unwrap();
    b.catalog.rates.insert((1, 2), RatePolicy { window: W, limits: OPEN }, u64::MAX).unwrap();
    b.catalog.selected.insert((1, 1), v2);
    let c = request(&mut b);
    unchanged(&mut b, c, Reason::Policy);
    unchanged(&mut b, Request { versions: v2, ..c }, Reason::Limit(Limit::Day));
    let other = accepted(core(&mut b, Request { scope: 2, ..c }));
    assert_eq!(totals(&b, first), (2, 579, 579, 1, 128, 64));
    assert_eq!(totals(&b, other), totals(&b, first));
}

#[test]
fn changed_rate_window_shape_locks_without_dropping_counters() {
    for window in [Window { width: 20, ..W }, Window { origin: 1, ..W }] {
        let mut b = fixture(example(), UNLIMITED, OPEN);
        let a = request(&mut b);
        let c = request(&mut b);
        accepted(core(&mut b, a));
        let v2 = Versions { rate: 2, ..V1 };
        b.catalog.rates.insert((1, 2), RatePolicy { window, limits: OPEN }, u64::MAX).unwrap();
        b.catalog.selected.insert((1, 1), v2);
        unchanged(&mut b, Request { versions: v2, ..c }, Reason::Locked(Lock::WindowChanged));
        b.catalog.selected.insert((1, 1), V1);
        unchanged(&mut b, c, Reason::Locked(Lock::WindowChanged));
    }
}

#[test]
fn missing_policies_or_invalid_width_reject_without_starting_buckets() {
    for missing in 0..4 {
        let mut b = fixture(example(), UNLIMITED, OPEN);
        let v = Versions { price: 2, budget: 2, rate: 2 };
        if missing != 0 { b.catalog.prices.insert((1, 1, 2), example(), u64::MAX).unwrap(); }
        if missing != 1 { b.catalog.budgets.insert((1, 2), UNLIMITED, u64::MAX).unwrap(); }
        if missing != 2 {
            let width = if missing == 3 { 0 } else { 10 };
            b.catalog.rates.insert((1, 2), RatePolicy { window: Window { origin: 0, width }, limits: OPEN }, u64::MAX).unwrap();
        }
        b.catalog.selected.insert((1, 1), v);
        let a = Request { versions: v, ..request(&mut b) };
        unchanged(&mut b, a, Reason::Policy);
        assert_eq!(b.locked, None);
    }
}

#[test]
fn unpriced_extra_input_and_cost_overflow_are_request_errors() {
    let mut unknown = example();
    unknown.input.cached = ClassPrice::Unknown;
    for (prices, error) in [
        (unknown, CostError::Unpriced),
        (Prices { extras: None, ..example() }, CostError::Unpriced),
        (unit_price(u128::MAX), CostError::Overflow),
    ] {
        let mut b = fixture(prices, UNLIMITED, OPEN);
        let a = request(&mut b);
        unchanged(&mut b, a, Reason::Price(error));
        assert_eq!(b.locked, None);
    }
}

#[test]
fn utc_midnight_month_end_and_rate_window_edges() {
    for (day, month_total) in [(1, 1158), (31, 579), (60, 579)] {
        let mut b = fixture(example(), UNLIMITED, OPEN);
        let a = request(&mut b);
        let c = request(&mut b);
        b.clock.sample = sample(day * DAY - 1, 9);
        let first = accepted(core(&mut b, a));
        b.clock.sample = sample(day * DAY, 9);
        let next = accepted(core(&mut b, c));
        assert_eq!((first.day, next.day), (day - 1, day));
        assert_eq!(b.accounts.days.values().copied().collect::<Vec<_>>(), [579, 579]);
        assert_eq!(b.accounts.months[&(1, next.month)], month_total);
        assert_eq!(b.accounts.months[&(1, first.month)], month_total);
        assert_eq!(totals(&b, next), (2, 579, month_total, 2, 256, 128));
    }
    let mut b = fixture(example(), UNLIMITED, OPEN);
    let a = request(&mut b);
    let c = request(&mut b);
    b.clock.sample = sample(0, 9);
    let first = accepted(core(&mut b, a));
    b.clock.sample = sample(0, 10);
    let next = accepted(core(&mut b, c));
    assert_eq!((first.window, next.window), (0, 1));
    assert_eq!(totals(&b, first), (2, 1158, 1158, 1, 128, 64));
    assert_eq!(totals(&b, next), totals(&b, first));
}

#[test]
fn clock_anomalies_are_sticky_even_during_replay() {
    let start = sample(20, 20);
    for invalid in [
        Sample { utc: 19, ..start }, Sample { tick: 19, ..start },
        Sample { epoch: 2, ..start }, Sample { continuous: false, ..start },
        Sample { tick: 121, ..start }, Sample { utc: 61 * DAY, ..start },
    ] {
        let mut b = fixture(example(), UNLIMITED, OPEN);
        let a = request(&mut b);
        let c = request(&mut b);
        b.clock.sample = start;
        let old = accepted(b.reserve(a));
        let before = b.accounts.clone();
        b.clock.sample = invalid;
        assert_eq!(b.reserve(a), Outcome::Observed(old));
        assert_eq!(b.locked, Some(Lock::Clock));
        b.clock.sample = start;
        unchanged(&mut b, c, Reason::Locked(Lock::Clock));
        assert_eq!(b.accounts, before);
    }
}

#[test]
fn rejected_requests_advance_clock_watermark_and_detect_faults() {
    for guard in [false, true] {
        let mut b = fixture(example(), Budget { day: 579, ..UNLIMITED }, OPEN);
        let a = request(&mut b);
        let c = request(&mut b);
        accepted(b.reserve(a));
        let before = b.accounts.clone();
        b.clock.sample = sample(5, 5);
        if guard {
            assert_eq!(b.reserve(c), Outcome::Rejected(Reason::Outstanding));
        } else {
            unchanged(&mut b, c, Reason::Limit(Limit::Day));
        }
        b.clock.sample = sample(4, 5);
        assert_eq!(b.reserve(c), Outcome::Rejected(Reason::Locked(Lock::Clock)));
        b.clock.sample = sample(6, 6);
        unchanged(&mut b, c, Reason::Locked(Lock::Clock));
        assert_eq!(b.accounts, before);
    }
}

#[test]
fn invalid_calendar_and_unrepresentable_window_end_lock() {
    for now in [sample(91 * DAY, 0), sample(0, u64::MAX)] {
        let mut b = fixture(example(), UNLIMITED, OPEN);
        b.clock.max_utc_step = u64::MAX;
        b.clock.max_tick_step = u64::MAX;
        let a = request(&mut b);
        b.clock.sample = now;
        unchanged(&mut b, a, Reason::Locked(Lock::TimeIndex));
        b.clock.sample = sample(0, 0);
        unchanged(&mut b, a, Reason::Locked(Lock::TimeIndex));
    }
}

#[test]
fn outstanding_guard_survives_scope_month_window_and_free_reservations() {
    for prices in [example(), unit_price(0)] {
        let mut b = fixture(prices, UNLIMITED, OPEN);
        let a = request(&mut b);
        let c = Request { scope: 2, ..request(&mut b) };
        let old = accepted(b.reserve(a));
        let before = b.accounts.clone();
        b.clock.sample = sample(31 * DAY, 10);
        assert_eq!(b.reserve(c), Outcome::Rejected(Reason::Outstanding));
        assert_eq!(b.reserve(a), Outcome::Observed(old));
        assert_eq!(b.accounts, before);
    }
}

#[test]
fn reported_145_does_not_refund_an_obligation_of_579() {
    let mut b = fixture(example(), UNLIMITED, OPEN);
    let a = request(&mut b);
    let c = request(&mut b);
    let old = accepted(b.reserve(a));
    let before = b.accounts.clone();
    let usage = Usage { input: 100, cached: 20, write_30m: 30, write_12h: 10, total_writes: Some(40),
        output: 10, reasoning: 4, total_tokens: 110, extra_micro_usd: Some(0) };
    let estimate = example().estimate(Caps { input: a.input, output: a.output }, usage).unwrap();
    assert_eq!((old.amount, estimate.reported_micro_usd, old.amount - estimate.reported_micro_usd), (579,145,434));
    assert_eq!(b.reserve(c), Outcome::Rejected(Reason::Outstanding));
    assert_eq!(b.accounts, before);
}

#[test]
fn last_id_and_sequence_are_usable_exhaustion_never_wraps() {
    let mut b = fixture(example(), UNLIMITED, OPEN);
    b.last_id = u64::MAX - 1;
    let a = request(&mut b);
    assert_eq!(a.attempt, u64::MAX);
    let old = accepted(b.reserve(a));
    let before = b.accounts.clone();
    assert_eq!(b.issue(), Err(Reason::Locked(Lock::Id)));
    assert_eq!(b.reserve(a), Outcome::Observed(old));
    assert_eq!(b.accounts, before);

    let mut b = fixture(example(), UNLIMITED, OPEN);
    let a = request(&mut b);
    let c = request(&mut b);
    b.accounts.sequence = u64::MAX - 1;
    assert_eq!(accepted(core(&mut b, a)).sequence, u64::MAX);
    unchanged(&mut b, c, Reason::Locked(Lock::Sequence));
    unchanged(&mut b, c, Reason::Locked(Lock::Sequence));
}

#[test]
fn every_persisted_aggregate_accepts_max_then_locks_on_increment() {
    for field in [Limit::Day, Limit::Month, Limit::Requests, Limit::Input, Limit::Output] {
        let mut b = fixture(unit_price(1), UNLIMITED, OPEN);
        let a = Request { input: 1, output: 1, ..request(&mut b) };
        let c = Request { input: 1, output: 1, ..request(&mut b) };
        let mut traffic = Traffic::default();
        match field {
            Limit::Day => { b.accounts.days.insert((1, 0), u128::MAX - 2); }
            Limit::Month => { b.accounts.months.insert((1, 1), u128::MAX - 2); }
            Limit::Requests => traffic.requests = u64::MAX - 1,
            Limit::Input => traffic.input = u128::MAX - 1,
            Limit::Output => traffic.output = u128::MAX - 1,
            Limit::Request => unreachable!(),
        }
        b.accounts.traffic.insert((1, 1, 0), traffic);
        accepted(core(&mut b, a));
        unchanged(&mut b, c, Reason::Locked(Lock::Aggregate));
        assert_eq!(b.locked, Some(Lock::Aggregate));
    }
}

#[test]
fn positive_extra_cap_is_bound_once() {
    let prices = Prices { extras: Some(ExtraCharges::Capped(7)), ..example() };
    let mut b = fixture(prices, UNLIMITED, OPEN);
    let a = request(&mut b);
    let r = accepted(b.reserve(a));
    assert_eq!((r.extra_cap, r.amount), (7, 586));
    let before = b.accounts.clone();
    assert_eq!(b.reserve(a), Outcome::Observed(r));
    assert_eq!(b.accounts, before);
}

// Independent small-domain ledger: rebuild the expected buckets from unique
// accepted rows. No production transition, cap calculator or bucket lookup
// from the system under test supplies the expected admission decision.
fn oracle(rows: &[Record], req: Request, day: u64, window: u64, price: u128) -> Outcome {
    if let Some(old) = rows.iter().find(|r| r.request.attempt == req.attempt) {
        return if old.request == req { Outcome::Observed(*old) } else { Outcome::Rejected(Reason::BindingConflict) };
    }
    let amount = (req.input + req.output) * price;
    let scope: Vec<_> = rows.iter().filter(|r| r.request.scope == req.scope).collect();
    let in_window: Vec<_> = scope.iter().filter(|r| r.window == window).collect();
    let d: u128 = scope.iter().filter(|r| r.day == day).map(|r| r.amount).sum();
    let m: u128 = scope.iter().map(|r| r.amount).sum();
    let i: u128 = in_window.iter().map(|r| r.request.input).sum();
    let o: u128 = in_window.iter().map(|r| r.request.output).sum();
    for (violation, limit) in [
        (amount > 6, Limit::Request), (d + amount > 8, Limit::Day), (m + amount > 9, Limit::Month),
        (in_window.len() + 1 > 2, Limit::Requests), (i + req.input > 3, Limit::Input),
        (o + req.output > 3, Limit::Output),
    ] {
        if violation { return Outcome::Rejected(Reason::Limit(limit)); }
    }
    Outcome::Reserved(Record { request: req, amount, extra_cap: 0, day, month: 1, epoch: 1,
        window, sequence: rows.len() as u64 + 1 })
}

fn assert_reaggregated(rows: &[Record], actual: &Accounts) {
    let mut expected = Accounts::default();
    for r in rows {
        let q = r.request;
        assert!(expected.records.insert(q.attempt, *r).is_none());
        assert!(expected.operations.insert((q.owner, q.operation), q.attempt).is_none());
        *expected.days.entry((q.scope, r.day)).or_default() += r.amount;
        *expected.months.entry((q.scope, r.month)).or_default() += r.amount;
        let rate = expected.traffic.entry((q.scope, r.epoch, r.window)).or_default();
        rate.requests += 1;
        rate.input += q.input;
        rate.output += q.output;
        expected.shapes.insert(q.scope, W);
    }
    expected.sequence = rows.len() as u64;
    assert_eq!(*actual, expected);
}

#[test]
fn finite_traces_match_independent_admission_and_reaggregated_records() {
    let mut traces = 0;
    let mut outcomes = [0; 4];
    for price in 0..=2 {
        for first_caps in 0..9 {
            for second_caps in 0..9 {
                for flags in 0..32 {
                    let mut b = fixture(unit_price(price), Budget { request: 6, day: 8, month: 9 },
                        Traffic { requests: 2, input: 3, output: 3 });
                    let a = Request { input: first_caps / 3, output: first_caps % 3, ..request(&mut b) };
                    let c = Request { input: second_caps / 3, output: second_caps % 3,
                        scope: 1 + u64::from(flags & 1 != 0), ..request(&mut b) };
                    let (first, second) = if flags & 2 == 0 { (a, c) } else { (c, a) };
                    let day = u64::from(flags & 4 != 0);
                    let window = u64::from(flags & 8 != 0);
                    let last = if flags & 16 == 0 { first } else { Request { scope: 3 - first.scope, ..first } };
                    let mut rows = Vec::new();
                    for (req, d, w) in [(first, 0, 0), (second, day, window), (first, day, window), (last, day, window)] {
                        b.clock.sample = sample(d * DAY, w * 10);
                        let before = b.accounts.clone();
                        let expected = oracle(&rows, req, d, w, price);
                        assert_eq!(core(&mut b, req), expected);
                        match expected {
                            Outcome::Reserved(r) => { rows.push(r); outcomes[0] += 1; }
                            Outcome::Observed(_) => { assert_eq!(b.accounts, before); outcomes[1] += 1; }
                            Outcome::Rejected(Reason::BindingConflict) => { assert_eq!(b.accounts, before); outcomes[2] += 1; }
                            Outcome::Rejected(Reason::Limit(_)) => { assert_eq!(b.accounts, before); outcomes[3] += 1; }
                            other => panic!("unexpected oracle outcome {other:?}"),
                        }
                        assert_reaggregated(&rows, &b.accounts);
                    }
                    traces += 1;
                }
            }
        }
    }
    assert_eq!(traces, 7776);
    assert_eq!(outcomes.iter().sum::<usize>(), 31_104);
    assert!(outcomes.iter().all(|&count| count > 0));
}
