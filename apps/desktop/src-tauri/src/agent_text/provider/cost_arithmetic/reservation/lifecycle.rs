//! Serialized in-memory fixture. Only the writer mutates the book. Neither a
//! ticket nor a receipt is a dispatch capability. There is no I/O or Host here.
use super::*;
use super::super::Usage;
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Report {
    // Keep the validated classes so equal prices cannot disguise changed usage.
    input: [u128; 4],
    total_writes: Option<u128>,
    output: u128,
    reasoning: u128,
    extra: u128,
    estimate: u128,
    exceeded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Proof {
    reference: u64,
    request: Request,
    operation: u64,
    prior: u64,
    billed: u128,
}

// Trusted, synthetic inputs supplied independently of the adjustment request.
#[derive(Default)]
struct Authority {
    writer: Option<Owner>,
    evidence: BTreeMap<u64, Proof>,
}

impl Authority {
    fn validates(&self, proof: Proof, owner: Owner, revision: u64) -> bool {
        self.writer == Some(owner) && proof.request.owner == owner
            && proof.prior == revision && proof.reference != 0
            && self.evidence.get(&proof.reference) == Some(&proof)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    // This row IS the send intent. There is no separately writable intent flag.
    ReserveIntent,
    Usage(Report),
    Final(Proof),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ticket {
    request: Request,
    operation: u64,
    action: Action,
    sequence: u64,
    prior: u64,
    bound: u128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Receipt {
    ticket: Ticket,
    revision: u64,
    original: Record,
    before: u128,
    after: u128,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
struct Journal {
    revision: u64,
    last_ticket: u64,
    // Global operation IDs from the same never-recycled issuer as reservations.
    entries: BTreeMap<u64, Receipt>,
}

impl Journal {
    fn history(&self, attempt: u64) -> impl Iterator<Item = &Receipt> {
        self.entries.values().filter(move |r| r.ticket.request.attempt == attempt)
    }

    fn usage(&self, attempt: u64) -> Option<Report> {
        self.history(attempt).find_map(|r| match r.ticket.action {
            Action::Usage(report) => Some(report),
            _ => None,
        })
    }

    fn adjustment(&self, attempt: u64) -> Option<&Receipt> {
        self.history(attempt).find(|r| matches!(r.ticket.action, Action::Final(_)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop { WriteFailed, Uncertain, Mismatch, Recovery }

#[derive(Debug, PartialEq, Eq)]
enum Error {
    Refused(Reason),
    Invalid,
    UnknownUsage,
    CapExceeded,
    Conflict,
    Stopped(Stop),
    Quarantined,
}

impl From<Reason> for Error {
    fn from(value: Reason) -> Self { Self::Refused(value) }
}

type ResultOf<T> = Result<T, Error>;

#[derive(Default)]
struct Observations {
    pending: Option<Ticket>,
    declined: BTreeMap<u64, Ticket>,
    acknowledged: BTreeSet<u64>,
    stop: Option<Stop>,
    unknown: BTreeSet<u64>,
    high: BTreeMap<u64, u128>,
    conflicts: BTreeMap<u64, Report>,
}

struct Lifecycle {
    book: Book,
    journal: Journal,
    view: Observations,
    authority: Authority,
}

impl Lifecycle {
    fn new(book: Book) -> Self {
        Self { book, journal: Journal::default(), view: Observations::default(), authority: Authority::default() }
    }

    fn safety(&self) -> ResultOf<()> {
        if let Some(cause) = self.book.locked { return Err(Reason::Locked(cause).into()); }
        if let Some(stop) = self.view.stop { return Err(Error::Stopped(stop)); }
        if !self.view.conflicts.is_empty() { return Err(Error::Conflict); }
        if !self.view.unknown.is_empty() { return Err(Error::UnknownUsage); }
        Ok(())
    }

    // A final adjustment settles money only. The original usage remains binding
    // across all scopes and periods. Keep this out of the shared evidence path.
    fn check_caps(&self) -> ResultOf<()> {
        if self.journal.entries.values().any(|row| {
            matches!(row.ticket.action, Action::Usage(report) if report.exceeded)
        }) {
            return Err(Error::CapExceeded);
        }
        Ok(())
    }

    fn held(&self, attempt: u64) -> Option<u128> {
        let v = &self.view;
        let Some(record) = self.book.observe(attempt) else {
            return v.pending.filter(|t| t.request.attempt == attempt
                && v.stop == Some(Stop::Uncertain)).map(|t| t.bound);
        };
        let estimate = self.journal.usage(attempt).map_or(0, |u| u.estimate);
        let high = v.high.get(&attempt).copied().unwrap_or(0);
        let prior = record.amount.max(estimate);
        if let Some(row) = self.journal.adjustment(attempt) {
            if v.acknowledged.contains(&row.ticket.operation) {
                return Some(if v.conflicts.contains_key(&attempt) { row.after.max(high) } else { row.after });
            }
            return Some(prior.max(high).max(row.after));
        }
        let pending_bill = match v.pending {
            Some(Ticket { action: Action::Final(p), .. }) if p.request.attempt == attempt => p.billed,
            _ => 0,
        };
        Some(prior.max(high).max(pending_bill))
    }

    // Replays are reads, even with a different operation pending. Do not mint an
    // ID, consult today's prices for historical usage, or clear a safety stop.
    fn replay(&self, request: Request, op: u64, action: Action) -> ResultOf<Option<Ticket>> {
        if request.owner != self.book.owner { return Err(Reason::StaleOwner.into()); }
        let existing = self.journal.entries.get(&op).map(|r| r.ticket)
            .or_else(|| self.view.pending.filter(|p| p.operation == op))
            .or_else(|| self.view.declined.get(&op).copied());
        if existing.is_some_and(|t| t.request != request || t.action != action) {
            return Err(Reason::BindingConflict.into());
        }
        Ok(existing)
    }

    fn prepare(&mut self, request: Request, operation: u64, action: Action, bound: u128) -> ResultOf<Ticket> {
        self.safety()?;
        if self.view.pending.is_some() { return Err(Reason::Outstanding.into()); }
        if self.book.issued.get(&operation) != Some(&self.book.owner) {
            return Err(Reason::InvalidId.into());
        }
        let sequence = self.journal.last_ticket.checked_add(1)
            .ok_or_else(|| self.book.lock(Lock::Sequence))?;
        let ticket = Ticket { request, operation, action, sequence, prior: self.journal.revision, bound };
        self.journal.last_ticket = sequence;
        self.view.pending = Some(ticket);
        Ok(ticket)
    }

    fn submit_reservation(&mut self, request: Request) -> ResultOf<Ticket> {
        // Inspection samples time on replays too. No borrow or budget plan survives submission.
        self.book.inspect(request)?;
        if let Some(old) = self.replay(request, request.operation, Action::ReserveIntent)? {
            return Ok(old);
        }
        self.safety()?;
        self.check_caps()?;
        if self.view.declined.values().any(|t| t.request.attempt == request.attempt) {
            return Err(Reason::BindingConflict.into());
        }
        if self.book.accounts.outstanding() { return Err(Reason::Outstanding.into()); }
        let bound = self.quote(request)?;
        self.prepare(request, request.operation, Action::ReserveIntent, bound)
    }

    fn quote(&self, request: Request) -> ResultOf<u128> {
        let price = self.book.catalog.prices.current(
            (request.scope, request.model, request.versions.price), self.book.clock.previous.utc)?;
        price.reservation_bound(Caps { input: request.input, output: request.output })
            .map_err(|e| Reason::Price(e).into())
    }

    fn original(&mut self, request: Request) -> ResultOf<Record> {
        match self.book.inspect(request)? {
            Inspection::Existing(r) => Ok(r),
            Inspection::Vacant(_) => Err(Error::Invalid),
        }
    }

    fn report(&self, r: Record, usage: Usage) -> Option<Report> {
        let req = r.request;
        let key = (req.scope, req.model, req.versions.price);
        let (price, _) = self.book.catalog.prices.0.get(&key)?;
        let e = price.estimate(Caps { input: req.input, output: req.output }, usage).ok()?;
        if e.bound_micro_usd != r.amount { return None; }
        Some(Report {
            input: usage.classified().ok()?.values(), total_writes: usage.total_writes,
            output: usage.output, reasoning: usage.reasoning, extra: usage.extra_micro_usd?,
            estimate: e.reported_micro_usd, exceeded: e.exceeded,
        })
    }

    fn disconnected(&mut self, request: Request) -> ResultOf<()> {
        self.original(request)?;
        self.view.unknown.insert(request.attempt);
        Ok(())
    }

    fn submit_usage(&mut self, request: Request, op: u64, usage: Option<Usage>) -> ResultOf<Ticket> {
        let r = self.original(request)?;
        let id = request.attempt;
        let Some(report) = usage.and_then(|u| self.report(r, u)) else {
            self.view.unknown.insert(id);
            return Err(Error::UnknownUsage);
        };
        let action = Action::Usage(report);
        let previous = self.journal.usage(id).or_else(|| {
            match self.view.pending.filter(|p| p.request == request)?.action {
                Action::Usage(u) => Some(u),
                _ => None,
            }
        });
        let finalizing = self.view.pending.is_some_and(|t| t.request == request
            && matches!(t.action, Action::Final(_)));
        if previous.is_some_and(|u| u != report)
            || (previous.is_none() && (finalizing || self.journal.adjustment(id).is_some()))
        {
            self.view.conflicts.insert(id, report);
            self.observe_high(r, report.estimate)?;
            return Err(Error::Conflict);
        }
        if let Some(old) = self.replay(request, op, action)? { return Ok(old); }
        if previous.is_some() { return Err(Reason::OperationUsed.into()); }
        self.observe_high(r, report.estimate)?;
        self.prepare(request, op, action, r.amount)
    }

    fn observe_high(&mut self, r: Record, amount: u128) -> ResultOf<()> {
        let high = self.view.high.entry(r.request.attempt).or_default();
        *high = (*high).max(amount);
        // Sum owner holds, including other attempts' uncommitted observations.
        // Both amounts are nonnegative, so the original month also bounds its days.
        let total = self.book.accounts.records.values()
            .filter(|other| other.request.scope == r.request.scope && other.month == r.month)
            .try_fold(0u128, |sum, other| sum.checked_add(self.held(other.request.attempt)?));
        if total.is_none() { return Err(self.book.lock(Lock::Aggregate).into()); }
        Ok(())
    }

    fn submit_adjustment(&mut self, proof: Proof) -> ResultOf<Ticket> {
        let req = proof.request;
        let r = self.original(req)?;
        let action = Action::Final(proof);
        if let Some(old) = self.replay(req, proof.operation, action)? { return Ok(old); }
        if !self.authority.validates(proof, self.book.owner, self.journal.revision)
            || self.journal.adjustment(req.attempt).is_some()
            || self.journal.entries.values().any(|row| matches!(row.ticket.action,
                Action::Final(p) if p.reference == proof.reference))
        {
            return Err(Error::Invalid);
        }
        self.prepare(req, proof.operation, action, r.amount)
    }

    fn effective(&self, r: Record) -> u128 {
        let id = r.request.attempt;
        self.journal.adjustment(id).map_or_else(
            || self.journal.usage(id).map_or(r.amount, |u| r.amount.max(u.estimate)),
            |row| row.after)
    }

    fn totals(&mut self, r: Record, before: u128, after: u128) -> ResultOf<(u128, u128)> {
        let a = &self.book.accounts;
        let replace = |sum: &u128| sum.checked_sub(before)?.checked_add(after);
        let day = a.days.get(&(r.request.scope, r.day)).and_then(replace);
        let month = a.months.get(&(r.request.scope, r.month)).and_then(replace);
        day.zip(month).ok_or_else(|| self.book.lock(Lock::Aggregate).into())
    }

    fn stop(&mut self, t: Ticket, reason: Stop) -> ResultOf<()> {
        if reason == Stop::Recovery || self.view.pending != Some(t) || t.request.owner != self.book.owner
            || (reason == Stop::WriteFailed && self.journal.entries.contains_key(&t.operation))
        {
            return Err(Error::Invalid);
        }
        self.view.stop.get_or_insert(reason);
        Ok(())
    }

    fn decline(&mut self, ticket: Ticket) {
        self.view.declined.insert(ticket.operation, ticket);
        self.view.pending = None;
    }

    // An injected storage fault precedes publication. An unknown outcome can
    // also be injected after commit via stop(), with the very same owner view.
    fn write(&mut self, t: Ticket, fault: Option<Stop>) -> ResultOf<Receipt> {
        // Even an old commit replay must observe a newly broken clock.
        self.book.inspect(t.request)?;
        if let Some(old) = self.journal.entries.get(&t.operation) {
            return if old.ticket == t { Ok(*old) } else { Err(Error::Invalid) };
        }
        if self.view.pending != Some(t) || t.sequence != self.journal.last_ticket
            || t.prior != self.journal.revision || self.book.issued.get(&t.operation) != Some(&self.book.owner)
        {
            return Err(Error::Invalid);
        }
        self.safety()?;
        let revision = t.prior.checked_add(1).ok_or_else(|| self.book.lock(Lock::Sequence))?;
        if t.action == Action::ReserveIntent {
            self.check_caps()?;
            match self.quote(t.request) {
                Err(error) => { self.decline(t); return Err(error); }
                Ok(bound) if bound != t.bound => {
                    self.stop(t, Stop::Mismatch)?;
                    return Err(Error::Stopped(Stop::Mismatch));
                }
                Ok(_) => (),
            }
        }
        if let Some(stop) = fault {
            self.stop(t, stop)?;
            return Err(Error::Stopped(stop));
        }
        let (original, before, after) = match t.action {
            Action::ReserveIntent => {
                // The existing exclusive writer checks policy, clock, guard and all
                // six limits at commit. No fallible step follows its publication.
                match self.book.reserve(t.request) {
                    Outcome::Reserved(r) => (r, 0, r.amount),
                    Outcome::Rejected(reason) => {
                        self.decline(t);
                        return Err(reason.into());
                    }
                    Outcome::Observed(_) => return Err(Error::Invalid),
                }
            }
            action => {
                let r = self.original(t.request)?;
                self.safety()?;
                let id = r.request.attempt;
                if t.bound != r.amount || self.journal.adjustment(id).is_some() {
                    return Err(Error::Invalid);
                }
                let before = self.effective(r);
                let after = match action {
                    Action::Usage(u) if self.journal.usage(id).is_none() => before.max(u.estimate),
                    Action::Final(p) if self.authority.validates(p, self.book.owner, t.prior) => p.billed,
                    _ => return Err(Error::Invalid),
                };
                let (day, month) = self.totals(r, before, after)?;
                let a = &mut self.book.accounts;
                a.days.insert((r.request.scope, r.day), day);
                a.months.insert((r.request.scope, r.month), month);
                if matches!(action, Action::Final(_)) { a.finalized.insert(id); }
                (r, before, after)
            }
        };
        let receipt = Receipt { ticket: t, original, before, after, revision };
        self.journal.entries.insert(t.operation, receipt);
        self.journal.revision = revision;
        Ok(receipt)
    }

    fn observe_ack(&mut self, row: Receipt) -> ResultOf<bool> {
        let t = row.ticket;
        // Late ACKs remain usable as evidence even when the clock has locked.
        // Inspection observes time but must never reserve or consume a pending entry.
        let Ok(Inspection::Existing(original)) = self.book.inspect(t.request) else {
            return Err(Error::Invalid);
        };
        if original != row.original || self.journal.entries.get(&t.operation) != Some(&row)
            || self.book.accounts.operations.get(&(t.request.owner, t.request.operation)) != Some(&t.request.attempt)
            || row.original.request != t.request || row.original.amount != t.bound
            || t.prior.checked_add(1) != Some(row.revision)
        {
            return Err(Error::Invalid);
        }
        if self.view.acknowledged.contains(&t.operation) { return Ok(false); }
        if self.view.pending != Some(t) || row.revision != self.journal.revision {
            return Err(Error::Invalid);
        }
        self.view.acknowledged.insert(t.operation);
        self.view.pending = None;
        Ok(true)
    }

    // The separate Host driver still has to check identity, deadline, consent,
    // revocation and Queued. This query never changes execution state.
    fn confirmed_reservation(&mut self, request: Request) -> bool {
        let Ok(r) = self.original(request) else { return false; };
        let Some(row) = self.journal.entries.get(&request.operation) else { return false; };
        let c = &self.book.catalog;
        let v = request.versions;
        let utc = self.book.clock.previous.utc;
        self.safety().is_ok() && self.check_caps().is_ok() && self.view.pending.is_none()
            && self.view.acknowledged.contains(&request.operation)
            && row.original == r && row.ticket.action == Action::ReserveIntent
            && row.revision == self.journal.revision
            && c.selected.get(&(request.scope, request.model)) == Some(&v)
            && c.prices.current((request.scope, request.model, v.price), utc).is_ok()
            && c.budgets.current((request.scope, v.budget), utc).is_ok()
            && c.rates.current((request.scope, v.rate), utc).is_ok()
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            schema: 1, writer: self.book.owner, epoch: self.book.clock.previous.epoch,
            issued: self.book.issued.clone(), last_id: self.book.last_id,
            accounts: self.book.accounts.clone(), journal: self.journal.clone(),
        }
    }

    // The harness keeps an independent, exact reference image. This models a
    // trusted continuity check, NOT detection of rollback on real storage.
    fn restore(image: Option<Snapshot>, witness: &Snapshot, mut fresh: Book) -> ResultOf<Self> {
        let s = image.ok_or(Error::Quarantined)?;
        if &s != witness || s.schema != 1 || fresh.owner.instance == 0
            || fresh.owner.instance == s.writer.instance
            || s.writer.generation.checked_add(1) != Some(fresh.owner.generation)
            || fresh.clock.sample.epoch <= s.epoch || fresh.clock.read().is_err()
            || fresh.accounts != Accounts::default() || !fresh.issued.is_empty()
            || s.issued.keys().next_back().copied().unwrap_or(0) != s.last_id
            || u64::try_from(s.journal.entries.len()).ok() != Some(s.journal.revision)
            || s.journal.last_ticket < s.journal.revision
        {
            return Err(Error::Quarantined);
        }
        fresh.issued = s.issued;
        fresh.last_id = s.last_id;
        fresh.accounts = s.accounts;
        Ok(Self {
            book: fresh, journal: s.journal, authority: Authority::default(),
            view: Observations { stop: Some(Stop::Recovery), ..Observations::default() },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    schema: u32,
    writer: Owner,
    epoch: u64,
    issued: BTreeMap<u64, Owner>,
    last_id: u64,
    accounts: Accounts,
    journal: Journal,
}

mod tests;
