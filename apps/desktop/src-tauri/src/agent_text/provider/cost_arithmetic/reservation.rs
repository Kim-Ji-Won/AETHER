//! In-memory accounting fixture. The harness owns the clock, issuer and policy catalog.
use super::{Caps, CostError, ExtraCharges, Prices};
use std::collections::{btree_map::Entry, BTreeMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Owner { instance: u64, generation: u64 }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Versions { price: u64, budget: u64, rate: u64 }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
    attempt: u64,
    operation: u64,
    owner: Owner,
    scope: u64,
    model: u64,
    versions: Versions,
    input: u128,
    output: u128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window { origin: u64, width: u64 }

impl Window {
    fn index(self, tick: u64) -> Result<u64, Reason> {
        if self.width == 0 { return Err(Reason::Policy); }
        let invalid = || Reason::Locked(Lock::TimeIndex);
        let elapsed = tick.checked_sub(self.origin).ok_or_else(invalid)?;
        let start = tick.checked_sub(elapsed % self.width).ok_or_else(invalid)?;
        // A representable exclusive end is part of a valid half-open window.
        start.checked_add(self.width).ok_or_else(invalid)?;
        Ok(elapsed / self.width)
    }
}

#[derive(Clone, Copy)]
struct Budget { request: u128, day: u128, month: u128 }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Traffic { requests: u64, input: u128, output: u128 }

#[derive(Clone, Copy)]
struct RatePolicy { window: Window, limits: Traffic }

// Each version has its own immutable namespace; registering a different budget
// version cannot change the price (or Ecap) associated with an existing version.
struct PolicyTable<K, V>(BTreeMap<K, (V, u64)>);

impl<K, V> Default for PolicyTable<K, V> {
    fn default() -> Self { Self(BTreeMap::new()) }
}

impl<K: Ord, V: Copy> PolicyTable<K, V> {
    fn insert(&mut self, key: K, value: V, expires: u64) -> Result<(), Reason> {
        match self.0.entry(key) {
            Entry::Vacant(entry) => { entry.insert((value, expires)); Ok(()) }
            Entry::Occupied(_) => Err(Reason::VersionExists),
        }
    }

    fn current(&self, key: K, utc: u64) -> Result<V, Reason> {
        let &(value, expires) = self.0.get(&key).ok_or(Reason::Policy)?;
        if utc >= expires { return Err(Reason::Expired); }
        Ok(value)
    }
}

#[derive(Default)]
struct Catalog {
    selected: BTreeMap<(u64, u64), Versions>,
    prices: PolicyTable<(u64, u64, u64), Prices>,
    budgets: PolicyTable<(u64, u64), Budget>,
    rates: PolicyTable<(u64, u64), RatePolicy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lock { Clock, TimeIndex, WindowChanged, Id, Sequence, Aggregate }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Limit { Request, Day, Month, Requests, Input, Output }

#[derive(Debug, PartialEq, Eq)]
enum Reason {
    StaleOwner, InvalidId, BindingConflict, OperationUsed, VersionExists,
    Outstanding, Policy, Expired, Price(CostError), Limit(Limit), Locked(Lock),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sample {
    // Seconds since 2024-01-01 UTC. The fixture calendar covers Q1 of that leap year.
    utc: u64,
    tick: u64,
    epoch: u64,
    continuous: bool,
}

impl Sample {
    fn periods(self) -> Result<(u64, u8), Lock> {
        let day = self.utc / 86_400;
        let month = match day {
            0..=30 => 1,
            31..=59 => 2,
            60..=90 => 3,
            _ => return Err(Lock::TimeIndex),
        };
        Ok((day, month))
    }
}

// A trusted harness sample is independent of Request. Its jump tolerances are
// fixture inputs, not product policy. A rejected request still consumes a sample.
struct Clock {
    sample: Sample,
    previous: Sample,
    max_utc_step: u64,
    max_tick_step: u64,
}

impl Clock {
    fn read(&mut self) -> Result<Sample, Lock> {
        let now = self.sample;
        let before = self.previous;
        if !now.continuous || now.epoch == 0 || now.epoch != before.epoch
            || now.utc.checked_sub(before.utc).is_none_or(|d| d > self.max_utc_step)
            || now.tick.checked_sub(before.tick).is_none_or(|d| d > self.max_tick_step)
        {
            return Err(Lock::Clock);
        }
        now.periods()?;
        self.previous = now;
        Ok(now)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Record {
    request: Request,
    amount: u128,
    extra_cap: u128,
    day: u64,
    month: u8,
    epoch: u64,
    window: u64,
    sequence: u64,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
struct Accounts {
    records: BTreeMap<u64, Record>,
    finalized: std::collections::BTreeSet<u64>,
    operations: BTreeMap<(Owner, u64), u64>,
    days: BTreeMap<(u64, u64), u128>,
    months: BTreeMap<(u64, u8), u128>,
    traffic: BTreeMap<(u64, u64, u64), Traffic>,
    shapes: BTreeMap<u64, Window>,
    sequence: u64,
}

impl Accounts {
    fn outstanding(&self) -> bool {
        self.records.keys().any(|id| !self.finalized.contains(id))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome { Reserved(Record), Observed(Record), Rejected(Reason) }

enum Inspection<'a> {
    Existing(Record),
    Vacant(VacantAttempt<'a>),
}

// The validated vacant attempt retains the same exclusive writer until commit.
struct VacantAttempt<'a> {
    book: &'a mut Book,
    request: Request,
}

impl VacantAttempt<'_> {
    fn reserve(self) -> Outcome {
        match self.book.plan(self.request, self.book.clock.previous) {
            Ok(change) => {
                let record = change.record;
                change.commit(&mut self.book.accounts);
                Outcome::Reserved(record)
            }
            Err(Reason::Locked(cause)) => Outcome::Rejected(self.book.lock(cause)),
            Err(reason) => Outcome::Rejected(reason),
        }
    }
}

struct Book {
    owner: Owner,
    // The issuer mints a number in each of two independent ID domains at once.
    // Numbers are never returned to the pool on scope or generation changes.
    issued: BTreeMap<u64, Owner>,
    last_id: u64,
    catalog: Catalog,
    clock: Clock,
    locked: Option<Lock>,
    accounts: Accounts,
}

impl Book {
    fn lock(&mut self, cause: Lock) -> Reason {
        Reason::Locked(*self.locked.get_or_insert(cause))
    }

    fn issue(&mut self) -> Result<u64, Reason> {
        if let Some(cause) = self.locked { return Err(Reason::Locked(cause)); }
        if self.owner.instance == 0 || self.owner.generation == 0 { return Err(Reason::InvalidId); }
        let id = self.last_id.checked_add(1).ok_or_else(|| self.lock(Lock::Id))?;
        self.issued.insert(id, self.owner);
        self.last_id = id;
        Ok(id)
    }

    fn observe(&self, attempt: u64) -> Option<Record> {
        self.accounts.records.get(&attempt).copied()
    }

    // The controlled entry and the internal accounting exercise share inspection.
    // There is no caller-supplied time, bucket, amount or switch to disable the guard.
    fn inspect(&mut self, req: Request) -> Result<Inspection<'_>, Reason> {
        match self.clock.read() {
            Err(cause) => { self.lock(cause); }
            Ok(now) => {
                // Clock faults in established windows also count during replay or rejection.
                if self.accounts.shapes.values().any(|shape| shape.index(now.tick).is_err()) {
                    self.lock(Lock::TimeIndex);
                }
            }
        }
        if req.owner != self.owner { return Err(Reason::StaleOwner); }
        if let Some(old) = self.observe(req.attempt) {
            if old.request == req { return Ok(Inspection::Existing(old)); }
            return Err(Reason::BindingConflict);
        }
        if let Some(cause) = self.locked { return Err(Reason::Locked(cause)); }
        if self.issued.get(&req.attempt) != Some(&self.owner)
            || self.issued.get(&req.operation) != Some(&self.owner)
            || [req.scope, req.model, req.versions.price, req.versions.budget, req.versions.rate].contains(&0)
        {
            return Err(Reason::InvalidId);
        }
        if self.accounts.operations.contains_key(&(self.owner, req.operation)) {
            return Err(Reason::OperationUsed);
        }
        Ok(Inspection::Vacant(VacantAttempt { book: self, request: req }))
    }

    fn reserve(&mut self, req: Request) -> Outcome {
        match self.inspect(req) {
            Ok(Inspection::Existing(old)) => Outcome::Observed(old),
            Err(reason) => Outcome::Rejected(reason),
            // A zero amount still blocks. Finalization never removes the original record.
            Ok(Inspection::Vacant(ref entry)) if entry.book.accounts.outstanding() => Outcome::Rejected(Reason::Outstanding),
            Ok(Inspection::Vacant(entry)) => entry.reserve(),
        }
    }

    fn plan(&self, req: Request, now: Sample) -> Result<Change, Reason> {
        let v = req.versions;
        if self.catalog.selected.get(&(req.scope, req.model)) != Some(&v) { return Err(Reason::Policy); }
        let prices = self.catalog.prices.current((req.scope, req.model, v.price), now.utc)?;
        let budget = self.catalog.budgets.current((req.scope, v.budget), now.utc)?;
        let rate = self.catalog.rates.current((req.scope, v.rate), now.utc)?;
        if rate.window.width == 0 { return Err(Reason::Policy); }
        if self.accounts.shapes.get(&req.scope).is_some_and(|old| *old != rate.window) {
            return Err(Reason::Locked(Lock::WindowChanged));
        }
        let window = rate.window.index(now.tick)?;
        let (day, month) = now.periods().map_err(Reason::Locked)?;
        let amount = prices.reservation_bound(Caps { input: req.input, output: req.output }).map_err(Reason::Price)?;
        let extra_cap = match prices.extras.ok_or(Reason::Policy)? {
            ExtraCharges::Capped(cap) => cap,
            ExtraCharges::Excluded => 0,
        };
        let a = &self.accounts;
        let day_total = a.days.get(&(req.scope, day)).copied().unwrap_or(0)
            .checked_add(amount).ok_or(Reason::Locked(Lock::Aggregate))?;
        let month_total = a.months.get(&(req.scope, month)).copied().unwrap_or(0)
            .checked_add(amount).ok_or(Reason::Locked(Lock::Aggregate))?;
        let old = a.traffic.get(&(req.scope, now.epoch, window)).copied().unwrap_or_default();
        let traffic = Traffic {
            requests: old.requests.checked_add(1).ok_or(Reason::Locked(Lock::Aggregate))?,
            input: old.input.checked_add(req.input).ok_or(Reason::Locked(Lock::Aggregate))?,
            output: old.output.checked_add(req.output).ok_or(Reason::Locked(Lock::Aggregate))?,
        };
        for (actual, cap, which) in [
            (amount, budget.request, Limit::Request), (day_total, budget.day, Limit::Day),
            (month_total, budget.month, Limit::Month),
            (u128::from(traffic.requests), u128::from(rate.limits.requests), Limit::Requests),
            (traffic.input, rate.limits.input, Limit::Input), (traffic.output, rate.limits.output, Limit::Output),
        ] {
            if actual > cap { return Err(Reason::Limit(which)); }
        }
        let sequence = a.sequence.checked_add(1).ok_or(Reason::Locked(Lock::Sequence))?;
        let record = Record { request: req, amount, extra_cap, day, month, epoch: now.epoch, window, sequence };
        Ok(Change { record, shape: rate.window, day_total, month_total, traffic })
    }
}

// Only touched buckets are staged. All fallible domain checks finish before commit;
// the exclusive borrow spans inspection, planning and publication of the change.
struct Change {
    record: Record,
    shape: Window,
    day_total: u128,
    month_total: u128,
    traffic: Traffic,
}

impl Change {
    fn commit(self, a: &mut Accounts) {
        let r = self.record;
        let req = r.request;
        a.days.insert((req.scope, r.day), self.day_total);
        a.months.insert((req.scope, r.month), self.month_total);
        a.traffic.insert((req.scope, r.epoch, r.window), self.traffic);
        a.shapes.insert(req.scope, self.shape);
        a.operations.insert((req.owner, req.operation), req.attempt);
        a.records.insert(req.attempt, r);
        a.sequence = r.sequence;
    }
}

mod lifecycle;
mod tests;
