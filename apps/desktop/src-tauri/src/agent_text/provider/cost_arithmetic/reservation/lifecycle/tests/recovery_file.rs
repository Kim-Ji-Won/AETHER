//! #82. Closed, test-only interchange for one synthetic writer and clock epoch.
//! Big endian, schema 1, micro-USD. No live state, raw text, or executable authority.
//! A successful read always leaves recovery locked. No fsync or crash guarantees.
use super::*;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const ITEMS: usize = 8; // issued IDs and receipts, independently counted
const ATTEMPTS: usize = 3; // reservations and each kind of aggregate
const FRAME: usize = 500; // largest payload: receipt with a full usage report
// Envelope, five u16 counts, eight issued IDs, three reservations, three usages,
// two adjustments, three sets of buckets and one optional conflict. Includes
// each u16 frame length. F17/F18 exercise this exact valid file and the next byte.
const FILE_LIMIT: usize = 62 + 10 + 8 * 26 + 3 * 356 + 3 * 502 + 2 * 500
    + 3 * (34 + 27 + 66) + 1 + 2 + 274;
const MAGIC: u32 = u32::from_be_bytes(*b"G5RF");
const SCHEMA: u8 = 1;
const MICRO_USD: u8 = 1;

#[derive(Debug, PartialEq, Eq)]
enum Reject {
    Io, Size, Count, Memory, Truncated, Format, Arithmetic, Binding, Order,
    Duplicate, Policy, Usage, Accounting, Adjustment, Conflict, Continuity,
}
type Check<T> = Result<T, Reject>;

fn require(ok: bool, error: Reject) -> Check<()> {
    if ok { Ok(()) } else { Err(error) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Header {
    writer: Owner,
    epoch: u64,
    last_id: u64,
    revision: u64,
    last_ticket: u64,
    reservations: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Conflict {
    request: Request,
    usage_op: u64,
    final_op: u64,
    observed_after: u64,
    report: Report,
}

type Issued = (u64, Owner);
type Day = ((u64, u64), u128);
type Month = ((u64, u8), u128);
type WindowTotal = ((u64, u64, u64), Traffic);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Totals {
    days: Vec<Day>,
    months: Vec<Month>,
    traffic: Vec<WindowTotal>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Image {
    header: Header,
    issued: Vec<Issued>,
    rows: Vec<Receipt>,
    totals: Totals,
    conflict: Option<Conflict>,
}

// Export only. A late observation needs its own explicit record (F09).
fn export(m: &Lifecycle) -> Image {
    let s = m.snapshot();
    let mut rows: Vec<_> = s.journal.entries.into_values().collect();
    rows.sort_unstable_by_key(|r| r.revision);
    Image {
        header: Header {
            writer: s.writer, epoch: s.epoch, last_id: s.last_id,
            revision: s.journal.revision, last_ticket: s.journal.last_ticket,
            reservations: s.accounts.sequence,
        },
        issued: s.issued.into_iter().collect(),
        rows,
        totals: Totals {
            days: s.accounts.days.into_iter().collect(),
            months: s.accounts.months.into_iter().collect(),
            traffic: s.accounts.traffic.into_iter().collect(),
        },
        conflict: None,
    }
}

// Private, exclusive-create files. Never recursively remove a directory or
// remove a file whose create_new failed. The writer is closed before open().
struct Trial {
    dir: PathBuf,
    created: bool,
}

impl Trial {
    fn new() -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::DirBuilderExt;
        static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
        let n = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("aether-g5-{}-{n}", std::process::id()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        assert!(builder.create(&dir).is_ok(), "private fixture directory");
        Self { dir, created: false }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(self.dir.join("fixture"))?;
        self.created = true;
        file.write_all(bytes)?;
        drop(file);
        Ok(())
    }

    fn open(&self) -> Check<File> {
        File::open(self.dir.join("fixture")).map_err(|_| Reject::Io)
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        if self.created {
            let _ = fs::remove_file(self.dir.join("fixture"));
        }
        let _ = fs::remove_dir(&self.dir);
    }
}

// One fixed input buffer. Even a lying length or a growing file cannot make
// the reader consume more than FILE_LIMIT + one byte to distinguish EOF.
fn read_bounded(mut reader: impl Read, buf: &mut [u8; FILE_LIMIT + 1]) -> Check<&[u8]> {
    let mut used = 0;
    loop {
        let n = reader.read(buf.get_mut(used..).ok_or(Reject::Size)?).map_err(|_| Reject::Io)?;
        if n == 0 { return buf.get(..used).ok_or(Reject::Size); }
        used = used.checked_add(n).ok_or(Reject::Size)?;
        require(used <= FILE_LIMIT, Reject::Size)?;
    }
}

// Closed positional records. Every field is mandatory, including the tag
// for an absent value. Reject unconsumed bytes both within frames and at EOF.
trait Wire: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn get(input: &mut &[u8]) -> Check<Self>;
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Check<&'a [u8]> {
    let (part, rest) = input.split_at_checked(n).ok_or(Reject::Truncated)?;
    *input = rest;
    Ok(part)
}

macro_rules! integer {
    ($ty:ty) => {
        impl Wire for $ty {
            fn put(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_be_bytes()); }
            fn get(input: &mut &[u8]) -> Check<Self> {
                let bytes = take(input, size_of::<Self>())?;
                Ok(Self::from_be_bytes(bytes.try_into().map_err(|_| Reject::Format)?))
            }
        }
    };
}
integer!(u8);
integer!(u16);
integer!(u32);
integer!(u64);
integer!(u128);

impl Wire for bool {
    fn put(&self, out: &mut Vec<u8>) { u8::from(*self).put(out); }
    fn get(input: &mut &[u8]) -> Check<Self> {
        match u8::get(input)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Reject::Format),
        }
    }
}

impl<A: Wire, B: Wire> Wire for (A, B) {
    fn put(&self, out: &mut Vec<u8>) { self.0.put(out); self.1.put(out); }
    fn get(input: &mut &[u8]) -> Check<Self> { Ok((A::get(input)?, B::get(input)?)) }
}

impl Wire for (u64, u64, u64) {
    fn put(&self, out: &mut Vec<u8>) {
        self.0.put(out);
        self.1.put(out);
        self.2.put(out);
    }
    fn get(input: &mut &[u8]) -> Check<Self> {
        Ok((u64::get(input)?, u64::get(input)?, u64::get(input)?))
    }
}

impl Wire for [u128; 4] {
    fn put(&self, out: &mut Vec<u8>) {
        for n in self { n.put(out); }
    }
    fn get(input: &mut &[u8]) -> Check<Self> {
        let mut counts = [0; 4];
        for n in &mut counts { *n = u128::get(input)?; }
        Ok(counts)
    }
}

impl Wire for Option<u128> {
    fn put(&self, out: &mut Vec<u8>) {
        self.is_some().put(out);
        if let Some(value) = self { value.put(out); }
    }
    fn get(input: &mut &[u8]) -> Check<Self> {
        if bool::get(input)? { Ok(Some(u128::get(input)?)) } else { Ok(None) }
    }
}

macro_rules! record {
    ($ty:ident { $($field:ident),+ }) => {
        impl Wire for $ty {
            fn put(&self, out: &mut Vec<u8>) { $(self.$field.put(out);)+ }
            fn get(input: &mut &[u8]) -> Check<Self> {
                Ok(Self { $($field: Wire::get(input)?),+ })
            }
        }
    };
}
record!(Owner { instance, generation });
record!(Header { writer, epoch, last_id, revision, last_ticket, reservations });
record!(Versions { price, budget, rate });
record!(Request { attempt, operation, owner, scope, model, versions, input, output });
record!(Record { request, amount, extra_cap, day, month, epoch, window, sequence });
record!(Report { input, total_writes, output, reasoning, extra, estimate, exceeded });
record!(Proof { reference, request, operation, prior, billed });
record!(Ticket { request, operation, action, sequence, prior, bound });
record!(Receipt { ticket, revision, original, before, after });
record!(Traffic { requests, input, output });
record!(Conflict { request, usage_op, final_op, observed_after, report });

impl Wire for Action {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Self::ReserveIntent => 1u8.put(out),
            Self::Usage(report) => { 2u8.put(out); report.put(out); }
            Self::Final(proof) => { 3u8.put(out); proof.put(out); }
        }
    }
    fn get(input: &mut &[u8]) -> Check<Self> {
        match u8::get(input)? {
            1 => Ok(Self::ReserveIntent),
            2 => Ok(Self::Usage(Report::get(input)?)),
            3 => Ok(Self::Final(Proof::get(input)?)),
            _ => Err(Reject::Format),
        }
    }
}

// Bounded producer for synthetic inputs only. No untrusted field controls
// variable-sized output. Mutations of wire lengths happen after encoding.
fn encode(image: &Image) -> Check<Vec<u8>> {
    fn frame<T: Wire>(out: &mut Vec<u8>, value: &T) -> Check<()> {
        let mut payload = Vec::with_capacity(FRAME);
        value.put(&mut payload);
        require(payload.len() <= FRAME, Reject::Size)?;
        let n = out.len().checked_add(2 + payload.len()).ok_or(Reject::Size)?;
        require(n <= FILE_LIMIT, Reject::Size)?;
        u16::try_from(payload.len()).map_err(|_| Reject::Size)?.put(out);
        out.extend_from_slice(&payload);
        Ok(())
    }
    fn section<T: Wire>(out: &mut Vec<u8>, items: &[T], max: usize) -> Check<()> {
        require(items.len() <= max, Reject::Count)?;
        require(out.len() <= FILE_LIMIT - 2, Reject::Size)?;
        u16::try_from(items.len()).map_err(|_| Reject::Count)?.put(out);
        for item in items { frame(out, item)?; }
        Ok(())
    }
    let mut bytes = Vec::with_capacity(FILE_LIMIT);
    MAGIC.put(&mut bytes);
    SCHEMA.put(&mut bytes);
    MICRO_USD.put(&mut bytes);
    image.header.put(&mut bytes);
    section(&mut bytes, &image.issued, ITEMS)?;
    section(&mut bytes, &image.rows, ITEMS)?;
    section(&mut bytes, &image.totals.days, ATTEMPTS)?;
    section(&mut bytes, &image.totals.months, ATTEMPTS)?;
    section(&mut bytes, &image.totals.traffic, ATTEMPTS)?;
    require(bytes.len() < FILE_LIMIT, Reject::Size)?;
    image.conflict.is_some().put(&mut bytes);
    if let Some(conflict) = &image.conflict { frame(&mut bytes, conflict)?; }
    require(bytes.len() <= FILE_LIMIT, Reject::Size)?;
    Ok(bytes)
}

// All variable-sized allocations driven by the file are charged here, including
// the second set of totals built during replay. This is a requested payload
// budget, excluding allocator metadata, the fixed input array and trusted fixtures.
const BUCKET_BYTES: usize = size_of::<Day>() + size_of::<Month>() + size_of::<WindowTotal>();
const HEAP_LIMIT: usize = ITEMS * (size_of::<Issued>() + size_of::<Receipt>())
    + ATTEMPTS * (size_of::<Position>() + 2 * BUCKET_BYTES);

struct BudgetLeft(usize);

impl BudgetLeft {
    fn vector<T>(&mut self, n: usize) -> Check<Vec<T>> {
        let bytes = n.checked_mul(size_of::<T>()).ok_or(Reject::Memory)?;
        self.0 = self.0.checked_sub(bytes).ok_or(Reject::Memory)?;
        let mut data = Vec::new();
        data.try_reserve_exact(n).map_err(|_| Reject::Memory)?;
        Ok(data)
    }
}

fn count(n: u16, limit: usize) -> Check<usize> {
    let n = usize::from(n);
    require(n <= limit, Reject::Count)?;
    Ok(n)
}

fn payload<'a>(input: &mut &'a [u8]) -> Check<&'a [u8]> {
    let len = usize::from(u16::get(input)?);
    require((1..=FRAME).contains(&len), Reject::Size)?;
    take(input, len)
}

fn decode_frame<T: Wire>(input: &mut &[u8]) -> Check<T> {
    let mut frame = payload(input)?;
    let value = T::get(&mut frame)?;
    require(frame.is_empty(), Reject::Format)?;
    Ok(value)
}

fn read_section<T: Wire>(input: &mut &[u8], limit: usize, mem: &mut BudgetLeft) -> Check<Vec<T>> {
    let n = count(u16::get(input)?, limit)?;
    // Preflight all frame boundaries before reserving any collection storage.
    let mut scan = *input;
    for _ in 0..n { payload(&mut scan)?; }
    let mut records = mem.vector(n)?;
    for _ in 0..n { records.push(decode_frame(input)?); }
    Ok(records)
}

fn decode(mut bytes: &[u8], mem: &mut BudgetLeft) -> Check<Image> {
    require(bytes.len() <= FILE_LIMIT, Reject::Size)?;
    require(u32::get(&mut bytes)? == MAGIC && u8::get(&mut bytes)? == SCHEMA
        && u8::get(&mut bytes)? == MICRO_USD, Reject::Format)?;
    let image = Image {
        header: Header::get(&mut bytes)?,
        issued: read_section(&mut bytes, ITEMS, mem)?,
        rows: read_section(&mut bytes, ITEMS, mem)?,
        totals: Totals {
            days: read_section(&mut bytes, ATTEMPTS, mem)?,
            months: read_section(&mut bytes, ATTEMPTS, mem)?,
            traffic: read_section(&mut bytes, ATTEMPTS, mem)?,
        },
        conflict: if bool::get(&mut bytes)? { Some(decode_frame(&mut bytes)?) } else { None },
    };
    require(bytes.is_empty(), Reject::Format)?;
    Ok(image)
}

// Evidence for the reservation instant comes from the independent historical
// policy fixture. No current clock, current policy selection or previous Instant.
struct History {
    catalog: Catalog,
    reservations: Vec<(Request, Sample)>,
}

impl History {
    fn terms(&self, record: Record) -> Check<(Prices, Budget, RatePolicy, Sample)> {
        let q = record.request;
        let v = q.versions;
        let mut matches = self.reservations.iter().filter(|(req, _)| *req == q);
        let &(_, at) = matches.next().ok_or(Reject::Policy)?;
        require(matches.next().is_none() && at.continuous, Reject::Policy)?;
        let prices = self.catalog.prices.current((q.scope, q.model, v.price), at.utc)
            .map_err(|_| Reject::Policy)?;
        let budget = self.catalog.budgets.current((q.scope, v.budget), at.utc)
            .map_err(|_| Reject::Policy)?;
        let rate = self.catalog.rates.current((q.scope, v.rate), at.utc)
            .map_err(|_| Reject::Policy)?;
        require(at.periods() == Ok((record.day, record.month)) && at.epoch == record.epoch
            && rate.window == WINDOW && rate.window.index(at.tick) == Ok(record.window),
            Reject::Policy)?;
        let caps = Caps { input: q.input, output: q.output };
        let bound = prices.reservation_bound(caps).map_err(|_| Reject::Arithmetic)?;
        let extra = match prices.extras {
            Some(ExtraCharges::Capped(amount)) => amount,
            Some(ExtraCharges::Excluded) => 0,
            None => return Err(Reject::Policy),
        };
        require(record.amount == bound && record.extra_cap == extra, Reject::Accounting)?;
        Ok((prices, budget, rate, at))
    }
}

fn validate_usage(r: Record, prices: Prices, report: Report) -> Check<()> {
    let input = report.input.into_iter().try_fold(0u128, u128::checked_add)
        .ok_or(Reject::Arithmetic)?;
    let usage = Usage {
        input, cached: report.input[1], write_30m: report.input[2], write_12h: report.input[3],
        total_writes: report.total_writes, output: report.output, reasoning: report.reasoning,
        total_tokens: input.checked_add(report.output).ok_or(Reject::Arithmetic)?,
        extra_micro_usd: Some(report.extra),
    };
    let caps = Caps { input: r.request.input, output: r.request.output };
    let e = prices.estimate(caps, usage).map_err(|_| Reject::Usage)?;
    require(e.bound_micro_usd == r.amount && e.reported_micro_usd == report.estimate
        && e.exceeded == report.exceeded, Reject::Usage)
}

#[derive(Debug, PartialEq, Eq)]
struct Position {
    original: Record,
    usage: Option<(u64, Report)>,
    billed: Option<(u64, u128)>,
    conflict: Option<Report>,
}

impl Position {
    fn effective(&self) -> u128 {
        self.billed.map_or_else(|| self.original.amount.max(self.estimate()), |(_, b)| b)
    }

    fn estimate(&self) -> u128 {
        self.usage.map_or(0, |(_, r)| r.estimate)
    }

    // This is a floor for a conservative hold, never an upper bound on lost observations.
    fn hold(&self) -> u128 {
        self.original.amount.max(self.estimate()).max(self.effective())
            .max(self.conflict.map_or(0, |r| r.estimate))
    }

    fn exceeded(&self) -> bool {
        self.usage.is_some_and(|(_, u)| u.exceeded)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Rebuilt {
    positions: Vec<Position>,
    totals: Totals,
}

fn bucket<K: Eq, V: Default>(rows: &mut Vec<(K, V)>, key: K) -> Check<&mut V> {
    let index = match rows.iter().position(|(k, _)| k == &key) {
        Some(i) => i,
        None => {
            let i = rows.len();
            require(i < rows.capacity(), Reject::Memory)?;
            rows.push((key, V::default()));
            i
        }
    };
    rows.get_mut(index).map(|(_, v)| v).ok_or(Reject::Accounting)
}

impl Totals {
    // Reconstruct each transition from the prior fold and original records.
    // The file's before/after, days, months and traffic are never seed values.
    fn replace(&mut self, r: Record, before: u128, after: u128) -> Check<(u128, u128)> {
        let update = |v: &mut u128| -> Check<u128> {
            *v = v.checked_sub(before).and_then(|x| x.checked_add(after)).ok_or(Reject::Arithmetic)?;
            Ok(*v)
        };
        let scope = r.request.scope;
        let day = update(bucket(&mut self.days, (scope, r.day))?)?;
        let month = update(bucket(&mut self.months, (scope, r.month))?)?;
        Ok((day, month))
    }

    fn reserve(&mut self, r: Record, budget: Budget, rate: RatePolicy) -> Check<()> {
        let (day, month) = self.replace(r, 0, r.amount)?;
        let q = r.request;
        let traffic = bucket(&mut self.traffic, (q.scope, r.epoch, r.window))?;
        traffic.requests = traffic.requests.checked_add(1).ok_or(Reject::Arithmetic)?;
        traffic.input = traffic.input.checked_add(q.input).ok_or(Reject::Arithmetic)?;
        traffic.output = traffic.output.checked_add(q.output).ok_or(Reject::Arithmetic)?;
        require(r.amount <= budget.request && day <= budget.day && month <= budget.month
            && traffic.requests <= rate.limits.requests && traffic.input <= rate.limits.input
            && traffic.output <= rate.limits.output, Reject::Policy)
    }
}

fn check_issuer(file: &Image) -> Check<()> {
    let h = file.header;
    require(h.writer.instance != 0 && h.writer.generation != 0 && h.epoch != 0, Reject::Binding)?;
    require(h.last_id == file.issued.len() as u64 && h.last_ticket <= h.last_id
        && h.revision == file.rows.len() as u64 && h.revision <= h.last_ticket, Reject::Order)?;
    for (i, &(id, owner)) in file.issued.iter().enumerate() {
        require(id == i as u64 + 1 && owner == h.writer, Reject::Binding)?;
    }
    Ok(())
}

fn rebuild(file: &Image, history: &History, mem: &mut BudgetLeft) -> Check<Rebuilt> {
    check_issuer(file)?;
    let h = file.header;
    let n = file.rows.iter().filter(|r| r.ticket.action == Action::ReserveIntent).count();
    require(n > 0 && n <= ATTEMPTS && n as u64 == h.reservations, Reject::Count)?;
    let mut positions: Vec<Position> = mem.vector(n)?;
    let mut totals = Totals {
        days: mem.vector(n)?, months: mem.vector(n)?, traffic: mem.vector(n)?,
    };
    let mut last = 0;
    let mut previous: Option<Sample> = None;
    for (i, row) in file.rows.iter().enumerate() {
        let t = row.ticket;
        let q = t.request;
        let r = row.original;
        require(t.prior == i as u64 && row.revision == i as u64 + 1
            && t.sequence > last && t.sequence <= h.last_ticket, Reject::Order)?;
        last = t.sequence;
        let issued = |id| file.issued.contains(&(id, q.owner));
        require(q.owner == h.writer && issued(q.attempt) && issued(q.operation)
            && issued(t.operation) && r.request == q && r.epoch == h.epoch
            && t.bound == r.amount, Reject::Binding)?;
        let prior = &file.rows[..i];
        require(!prior.iter().any(|p| p.ticket.operation == t.operation), Reject::Duplicate)?;
        let (prices, budget, rate, at) = history.terms(r)?;
        if t.action == Action::ReserveIntent {
            if let Some(old) = previous {
                require(at.utc >= old.utc && at.tick >= old.tick, Reject::Order)?;
            }
            previous = Some(at);
            require(t.operation == q.operation && r.sequence == positions.len() as u64 + 1,
                Reject::Binding)?;
            require(!positions.iter().any(|p| p.original.request.attempt == q.attempt),
                Reject::Duplicate)?;
            require(positions.iter().all(|p| p.billed.is_some() && !p.exceeded()), Reject::Order)?;
            require(row.before == 0 && row.after == r.amount, Reject::Accounting)?;
            totals.reserve(r, budget, rate)?;
            positions.push(Position { original: r, usage: None, billed: None, conflict: None });
            continue;
        }
        let p = positions.iter_mut().find(|p| p.original == r).ok_or(Reject::Binding)?;
        let before = p.effective();
        require(p.billed.is_none(), Reject::Duplicate)?;
        match t.action {
            Action::Usage(report) => {
                require(p.usage.is_none(), Reject::Duplicate)?;
                validate_usage(r, prices, report)?;
                p.usage = Some((t.operation, report));
            }
            Action::Final(proof) => {
                require(proof.reference != 0 && proof.request == q && proof.prior == t.prior
                    && proof.operation == t.operation, Reject::Binding)?;
                require(!prior.iter().any(|x| matches!(x.ticket.action,
                    Action::Final(old) if old.reference == proof.reference)), Reject::Duplicate)?;
                p.billed = Some((t.operation, proof.billed));
            }
            Action::ReserveIntent => return Err(Reject::Order),
        }
        let after = p.effective();
        require(row.before == before && row.after == after, Reject::Accounting)?;
        totals.replace(r, before, after)?;
    }

    if let Some(c) = file.conflict {
        let p = positions.iter_mut().find(|p| p.original.request == c.request)
            .ok_or(Reject::Conflict)?;
        let (op, previous) = p.usage.ok_or(Reject::Conflict)?;
        require(op == c.usage_op && p.billed.is_some_and(|(op, _)| op == c.final_op)
            && c.observed_after == h.revision && previous != c.report, Reject::Conflict)?;
        validate_usage(p.original, history.terms(p.original)?.0, c.report)?;
        p.conflict = Some(c.report);
    }
    totals.days.sort_unstable_by_key(|x| x.0);
    totals.months.sort_unstable_by_key(|x| x.0);
    totals.traffic.sort_unstable_by_key(|x| x.0);
    require(totals == file.totals, Reject::Accounting)?;
    Ok(Rebuilt { positions, totals })
}

// Independent of both arithmetic and the continuity comparison. A proof in
// the file is a claim. Match the entire historical binding, including owner.
fn check_adjustments(rows: &[Receipt], evidence: &[Proof]) -> Check<usize> {
    let mut verified = 0;
    for row in rows {
        if let Action::Final(proof) = row.ticket.action {
            let mut refs = evidence.iter().filter(|e| e.reference == proof.reference);
            require(refs.next() == Some(&proof) && refs.next().is_none(), Reject::Adjustment)?;
            verified += 1;
        }
    }
    Ok(verified)
}

// A separate synthetic reference, never constructed from the reopened file.
struct Witness(Image);

#[derive(Debug, PartialEq, Eq)]
enum Continuity { MatchesFixtureOnly }

#[derive(Debug, PartialEq, Eq)]
struct LockedReview {
    header: Header,
    verified: Rebuilt,
    verified_adjustments: usize,
    continuity: Continuity,
    recovery: Stop,
    unrecorded_exposure_unknown: bool,
}

impl LockedReview {
    fn outstanding(&self) -> bool {
        self.verified.positions.iter().any(|p| p.billed.is_none())
    }

    fn conflict_locked(&self) -> bool {
        self.verified.positions.iter().any(|p| p.conflict.is_some())
    }

    fn cap_locked(&self) -> bool {
        self.verified.positions.iter().any(Position::exceeded)
    }
}

fn review(mut reader: File, history: &History, evidence: &[Proof], witness: &Witness)
    -> Check<LockedReview>
{
    let mut bytes = [0; FILE_LIMIT + 1];
    let mut mem = BudgetLeft(HEAP_LIMIT);
    let file = decode(read_bounded(&mut reader, &mut bytes)?, &mut mem)?;
    let verified = rebuild(&file, history, &mut mem)?;
    let verified_adjustments = check_adjustments(&file.rows, evidence)?;
    require(file == witness.0, Reject::Continuity)?;
    Ok(LockedReview {
        header: file.header, verified, verified_adjustments,
        continuity: Continuity::MatchesFixtureOnly, recovery: Stop::Recovery,
        unrecorded_exposure_unknown: true,
    })
}

// Fixture builders and assertions below this line. The reader never sees a
// Lifecycle. Reference images are generated by a separate run of the fixture.
fn archive() -> History {
    History { catalog: book(MAX).catalog, reservations: vec![(R, sample(0, 0))] }
}

const AUTHORIZED: Proof = Proof { reference: 71, request: R, operation: 3, prior: 2, billed: 150 };

fn store(bytes: &[u8]) -> Trial {
    let mut trial = Trial::new();
    assert!(trial.write(bytes).is_ok());
    trial
}

fn inspect(image: &Image, history: &History, proofs: &[Proof], witness: &Witness)
    -> Check<LockedReview>
{
    let trial = store(&encode(image)?);
    review(trial.open()?, history, proofs, witness)
}

fn check_lock(v: &LockedReview) {
    assert_eq!(v.continuity, Continuity::MatchesFixtureOnly);
    assert_eq!(v.recovery, Stop::Recovery);
    assert!(v.unrecorded_exposure_unknown);
}

fn one(v: &LockedReview) -> &Position {
    check_lock(v);
    let [p] = v.verified.positions.as_slice() else { panic!("expected one reservation") };
    let totals = &v.verified.totals;
    assert_eq!(totals.days, [((1, 0), p.effective())]);
    assert_eq!(totals.months, [((1, 1), p.effective())]);
    assert_eq!(totals.traffic, [((1, 1, 0), Traffic {
        requests: 1, input: p.original.request.input, output: p.original.request.output,
    })]);
    p
}

fn report_image(u: Usage, settle: bool) -> Image {
    let mut m = reserved(MAX);
    let ticket = m.submit_usage(R, 2, Some(u)).unwrap();
    publish(&mut m, ticket);
    if settle {
        let proof = evidence(&mut m, 3, 150);
        let ticket = m.submit_adjustment(proof).unwrap();
        publish(&mut m, ticket);
    }
    export(&m)
}

#[test]
fn f01_f02_reopen_twice_and_hold_original() {
    for reported_usage in [false, true] {
        let make = || if reported_usage { reported(MAX) } else { reserved(MAX) };
        let witness = Witness(export(&make()));
        let trial = store(&encode(&export(&make())).unwrap());
        let first = review(trial.open().unwrap(), &archive(), &[], &witness).unwrap();
        let second = review(trial.open().unwrap(), &archive(), &[], &witness).unwrap();
        assert_eq!(first, second);
        let p = one(&first);
        assert_eq!((p.original.request.attempt, p.original.request.operation), (1, 1));
        assert_eq!((p.original.amount, p.effective(), p.hold()), (579, 579, 579));
        assert_eq!(p.usage.map(|(_, u)| u.estimate), reported_usage.then_some(145));
        assert_eq!(p.billed, None);
        assert!(first.outstanding() && !first.cap_locked());
        assert_eq!(first.header.revision, if reported_usage { 2 } else { 1 });
        assert_eq!((first.header.last_id, first.header.reservations), (8, 1));
    }
}

fn interrupted(committed: bool) -> Lifecycle {
    let mut m = reserved(MAX);
    let t = m.submit_usage(R, 2, Some(HIGH)).unwrap();
    if committed {
        m.write(t, None).unwrap();
        m.stop(t, Stop::Uncertain).unwrap();
    } else {
        assert_eq!(m.write(t, Some(Stop::WriteFailed)), Err(Error::Stopped(Stop::WriteFailed)));
    }
    m
}

#[test]
fn f03_f04_lost_observation_vs_lost_ack() {
    for committed in [false, true] {
        let witness = Witness(export(&interrupted(committed)));
        let original = interrupted(committed);
        let trial = store(&encode(&export(&original)).unwrap());
        assert_eq!(original.held(1), Some(600));
        assert!(!original.view.acknowledged.contains(&2));
        drop(original);
        let v = review(trial.open().unwrap(), &archive(), &[], &witness).unwrap();
        let p = one(&v);
        assert_eq!(p.original.amount, 579);
        assert_eq!(p.usage.map(|(_, u)| u.estimate), committed.then_some(600));
        let amount = if committed { 600 } else { 579 };
        assert_eq!((p.effective(), p.hold()), (amount, amount));
        assert_eq!(p.effective() - p.original.amount, if committed { 21 } else { 0 });
        assert!(v.outstanding() && v.unrecorded_exposure_unknown);
        assert_eq!(v.cap_locked(), committed);
        assert_eq!(v, review(trial.open().unwrap(), &archive(), &[], &witness).unwrap());
    }
}

#[test]
fn f05_f08_token_or_cost_excess_survives_final() {
    let token_only = Usage { input: 129, output: 0, total_tokens: 129, ..HIGH };
    for (usage, estimate, floor) in [(token_only, 129, 579), (HIGH, 600, 600)] {
        for settled in [false, true] {
            let witness = Witness(report_image(usage, settled));
            let file = report_image(usage, settled);
            let v = inspect(&file, &archive(), &[AUTHORIZED], &witness).unwrap();
            let p = one(&v);
            assert_eq!((p.original.amount, p.estimate(), p.hold()), (579, estimate, floor));
            assert_eq!(p.effective(), if settled { 150 } else { floor });
            assert_eq!(v.outstanding(), !settled);
            assert!(p.exceeded() && v.cap_locked());
        }
    }
}

#[test]
fn f08_refuse_later_reserve_even_in_another_scope_and_month() {
    // Both source histories are individually valid. Splice a settled excess
    // into the first position without changing any totals for the second.
    let mut m = adjusted(MAX);
    m.book.clock.sample = sample(31 * DAY, 10);
    let next = Request { scope: 2, ..NEXT };
    let t = m.submit_reservation(next).unwrap();
    publish(&mut m, t);
    let h = History {
        reservations: vec![(R, sample(0, 0)), (next, sample(31 * DAY, 10))],
        ..archive()
    };
    let mut f = export(&m);
    let mut other = adjusted(MAX);
    other.book.clock.sample = sample(31 * DAY, 10);
    let t = other.submit_reservation(next).unwrap();
    publish(&mut other, t);
    let w = Witness(export(&other));
    let v = inspect(&f, &h, &[AUTHORIZED], &w).unwrap();
    assert_eq!(v.verified.positions.len(), 2);
    for usage in [HIGH, Usage { input: 129, output: 0, total_tokens: 129, ..HIGH }] {
        f.rows[..3].copy_from_slice(&report_image(usage, true).rows);
        assert_eq!(inspect(&f, &h, &[AUTHORIZED], &w), Err(Reject::Order));
    }
}

#[test]
fn f06_f07_same_bytes_do_not_reveal_ack() {
    let witness = Witness(export(&adjusted(MAX)));
    let mut m = reported(MAX);
    let proof = evidence(&mut m, 3, 150);
    let t = m.submit_adjustment(proof).unwrap();
    let row = m.write(t, None).unwrap();
    let pre = encode(&export(&m)).unwrap();
    assert_eq!(m.held(1), Some(579));
    assert!(m.observe_ack(row).unwrap());
    let post = encode(&export(&m)).unwrap();
    assert_eq!(m.held(1), Some(150));
    drop(m);
    assert_eq!(pre, post);
    let reopen = |bytes| review(store(bytes).open().unwrap(), &archive(), &[AUTHORIZED], &witness).unwrap();
    let v = reopen(&pre);
    assert_eq!(v, reopen(&post));
    let p = one(&v);
    assert_eq!((p.original.amount, p.estimate(), p.billed), (579, 145, Some((3, 150))));
    assert_eq!((p.effective(), p.hold(), p.hold() - p.effective()), (150, 579, 429));
    assert_eq!(v.verified_adjustments, 1);
    assert!(!v.outstanding() && !v.cap_locked());
}

#[test]
fn f06_f07_balanced_forgery_fails_independent_evidence() {
    let witness = Witness(export(&adjusted(MAX)));
    let mut fake = export(&adjusted(MAX));
    let row = &mut fake.rows[2];
    let Action::Final(ref mut proof) = row.ticket.action else { unreachable!() };
    proof.billed = 0;
    row.after = 0;
    fake.totals.days[0].1 = 0;
    fake.totals.months[0].1 = 0;

    // Rebuild succeeds even with a coherent forged zero balance.
    // This must fail specifically at the independent historical proof check.
    let trial = store(&encode(&fake).unwrap());
    let mut input = [0; FILE_LIMIT + 1];
    let mut budget = BudgetLeft(HEAP_LIMIT);
    let file = decode(read_bounded(trial.open().unwrap(), &mut input).unwrap(), &mut budget).unwrap();
    let amounts = rebuild(&file, &archive(), &mut budget).unwrap();
    let p = &amounts.positions[0];
    assert_eq!((p.original.amount, p.estimate(), file.rows[2].before), (579, 145, 579));
    assert_eq!((p.effective(), p.hold()), (0, 579));
    assert_eq!(check_adjustments(&file.rows, &[AUTHORIZED]), Err(Reject::Adjustment));
    assert_eq!(review(trial.open().unwrap(), &archive(), &[AUTHORIZED], &witness),
        Err(Reject::Adjustment));

    // The same bytes can be legitimate with *separately* authorized zero billing.
    let zero = Proof { billed: 0, ..AUTHORIZED };
    let mut reference = reported(MAX);
    let proof = evidence(&mut reference, 3, 0);
    let t = reference.submit_adjustment(proof).unwrap();
    publish(&mut reference, t);
    let zero_witness = Witness(export(&reference));
    assert_eq!(file, zero_witness.0);
    let valid = review(trial.open().unwrap(), &archive(), &[zero], &zero_witness).unwrap();
    assert_eq!(one(&valid).billed, Some((3, 0)));
    assert!(!valid.outstanding());
    assert_eq!(review(trial.open().unwrap(), &archive(), &[], &zero_witness),
        Err(Reject::Adjustment));
    let none = inspect(&export(&reported(MAX)), &archive(), &[],
        &Witness(export(&reported(MAX)))).unwrap();
    assert_eq!(one(&none).billed, None);
    assert_eq!(none.verified_adjustments, 0);
    assert!(none.outstanding());
}

#[test]
fn f06_f07_every_proof_field_is_bound() {
    let trial = store(&encode(&export(&adjusted(MAX))).unwrap());
    let witness = Witness(export(&adjusted(MAX)));
    for evidence in [
        vec![], vec![AUTHORIZED, AUTHORIZED],
        vec![Proof { reference: 72, ..AUTHORIZED }],
        vec![Proof { request: NEXT, ..AUTHORIZED }],
        vec![Proof { request: Request { owner: Owner { instance: 6, ..OWNER }, ..R }, ..AUTHORIZED }],
        vec![Proof { request: Request { owner: Owner { generation: 2, ..OWNER }, ..R }, ..AUTHORIZED }],
        vec![Proof { operation: 4, ..AUTHORIZED }],
        vec![Proof { prior: 1, ..AUTHORIZED }],
        vec![Proof { billed: 151, ..AUTHORIZED }],
    ] {
        assert_eq!(review(trial.open().unwrap(), &archive(), &evidence, &witness),
            Err(Reject::Adjustment));
    }
}

fn with_conflict(m: &mut Lifecycle) -> Image {
    let old = m.journal.entries[&2];
    assert_eq!(m.submit_usage(R, 2, Some(LOW)), Ok(old.ticket));
    assert_eq!(m.observe_ack(old), Ok(false));
    assert_eq!(m.submit_usage(R, 2, Some(HIGH)), Err(Error::Conflict));
    assert_eq!(m.observe_ack(old), Ok(false));
    let mut data = export(m);
    data.conflict = Some(Conflict {
        request: R, usage_op: 2, final_op: 3, observed_after: m.journal.revision,
        report: m.view.conflicts[&1],
    });
    data
}

#[test]
fn f09_only_an_explicit_conflict_can_raise_the_review_hold() {
    let mut original = adjusted(MAX);
    let explicit = with_conflict(&mut original);
    let absent = export(&original);
    drop(original);
    let witness = Witness(with_conflict(&mut adjusted(MAX)));
    let visible = inspect(&explicit, &archive(), &[AUTHORIZED], &witness).unwrap();
    let hidden = inspect(&absent, &archive(), &[AUTHORIZED], &Witness(export(&adjusted(MAX)))).unwrap();
    for review in [&visible, &hidden] {
        let p = one(review);
        assert_eq!((p.estimate(), p.effective(), p.billed), (145, 150, Some((3, 150))));
        assert_eq!(p.original.amount - p.effective(), 429);
        assert_eq!((review.header.revision, review.verified_adjustments), (3, 1));
        assert!(!p.exceeded() && !review.outstanding());
    }
    assert!(visible.conflict_locked() && !hidden.conflict_locked());
    let p = one(&visible);
    assert_eq!(p.conflict.map(|r| r.estimate), Some(600));
    assert_eq!(p.hold(), 600);
    assert_eq!((one(&hidden).conflict, one(&hidden).hold()), (None, 579));
    assert_eq!(inspect(&absent, &archive(), &[AUTHORIZED], &witness), Err(Reject::Continuity));
    for field in 0..9 {
        let mut bad = explicit.clone();
        let c = bad.conflict.as_mut().unwrap();
        match field {
            0 => c.request.owner.generation += 1,
            1 => c.request.versions.price += 1,
            2 => c.usage_op = 3,
            3 => c.final_op = 2,
            4 => c.observed_after -= 1,
            5 => c.report.estimate += 1,
            6 => c.report.exceeded = false,
            7 => c.report.total_writes = Some(1),
            _ => c.report = one(&visible).usage.unwrap().1,
        }
        assert!(matches!(inspect(&bad, &archive(), &[AUTHORIZED], &witness),
            Err(Reject::Conflict | Reject::Usage)));
    }
}

fn free_catalog() -> Catalog {
    let mut c = book(MAX).catalog;
    c.prices.0.get_mut(&(1, 1, 1)).unwrap().0.input = InputClasses {
        uncached: ClassPrice::Allowed(Rate::new(0, 1).unwrap()),
        cached: ClassPrice::Excluded, write_30m: ClassPrice::Excluded, write_12h: ClassPrice::Excluded,
    };
    c
}

#[test]
fn f10_zero_unsettled_still_has_a_bucket() {
    let free = Request { output: 0, ..R };
    let make = || {
        let mut m = fixture(MAX);
        m.book.catalog = free_catalog();
        let t = m.submit_reservation(free).unwrap();
        publish(&mut m, t);
        export(&m)
    };
    let h = History { catalog: free_catalog(), reservations: vec![(free, sample(0, 0))] };
    let witness = Witness(make());
    let mut image = make();
    let v = inspect(&image, &h, &[], &witness).unwrap();
    assert_eq!(one(&v).effective(), 0);
    assert!(v.outstanding());
    image.totals.days.clear();
    assert_eq!(inspect(&image, &h, &[], &witness), Err(Reject::Accounting));
}

// Fill every bounded collection, including different scopes and three UTC
// months. Usage and adjustment occur after the original reservation period.
const THIRD: Request = Request { scope: 2, attempt: 7, operation: 7, ..R };
const PAIR: [Proof; 2] = [
    AUTHORIZED,
    Proof { reference: 72, request: NEXT, operation: 6, prior: 5, billed: 200 },
];

fn periods() -> History {
    History { catalog: book(MAX).catalog, reservations: vec![
        (R, sample(0, 0)), (NEXT, sample(31 * DAY, 10)), (THIRD, sample(60 * DAY, 20)),
    ] }
}

fn full() -> Image {
    let mut m = fixture(MAX);
    let dates = [sample(0, 0), sample(31 * DAY, 10), sample(60 * DAY, 20)];
    for (i, req) in [R, NEXT, THIRD].into_iter().enumerate() {
        let ticket = m.submit_reservation(req).unwrap();
        m.book.clock.sample = dates[i];
        publish(&mut m, ticket);
        if i < 2 { m.book.clock.sample = dates[i + 1]; }
        let usage = m.submit_usage(req, req.operation + 1, Some(LOW)).unwrap();
        publish(&mut m, usage);
        if i < 2 {
            let proof = Proof {
                reference: 71 + i as u64, request: req, operation: req.operation + 2,
                prior: m.journal.revision, billed: if i == 0 { 150 } else { 200 },
            };
            m.authority.writer = Some(OWNER);
            m.authority.evidence.insert(proof.reference, proof);
            let ticket = m.submit_adjustment(proof).unwrap();
            publish(&mut m, ticket);
        }
    }
    with_conflict(&mut m)
}

fn reject_mutation(change: impl FnOnce(&mut Image), expected: Reject) {
    let witness = Witness(export(&adjusted(MAX)));
    let mut bad = export(&adjusted(MAX));
    change(&mut bad);
    assert_eq!(inspect(&bad, &archive(), &[AUTHORIZED], &witness), Err(expected));
}

#[test]
fn f11_duplicate_operations_reports_proofs_and_attempts() {
    reject_mutation(|f| f.rows[1].ticket.operation = 1, Reject::Duplicate);
    reject_mutation(|f| f.rows[2].ticket.action = f.rows[1].ticket.action, Reject::Duplicate);
    reject_mutation(|f| {
        let mut row = f.rows[2];
        row.ticket.prior = 3;
        row.ticket.sequence = 4;
        row.ticket.operation = 4;
        row.revision = 4;
        row.ticket.action = Action::Final(Proof { operation: 4, prior: 3, ..AUTHORIZED });
        f.rows.push(row);
        f.header.last_ticket = 4;
        f.header.revision = 4;
    }, Reject::Duplicate);
    reject_mutation(|f| f.rows[2] = f.rows[1], Reject::Order);
    reject_mutation(|f| f.totals.days.push(f.totals.days[0]), Reject::Accounting);
    let w = Witness(full());
    let mut f = full();
    f.rows[5].ticket.action = Action::Final(Proof { reference: 71, ..PAIR[1] });
    assert_eq!(inspect(&f, &periods(), &PAIR, &w), Err(Reject::Duplicate));
    let mut f = full();
    let repeated = Request { attempt: 1, ..NEXT };
    f.rows[3].ticket.request = repeated;
    f.rows[3].original.request = repeated;
    let mut history = periods();
    history.reservations[1].0 = repeated;
    assert_eq!(inspect(&f, &history, &PAIR, &w), Err(Reject::Duplicate));
}

#[test]
fn f12_reject_misbound_receipts_and_sequence() {
    for change in [
        (|i: &mut Image| i.header.revision += 1) as fn(&mut Image),
        |i| i.rows[0].revision = 2,
        |i| i.rows[1].ticket.prior = u64::MAX,
        |i| i.rows[1].ticket.sequence = 1,
        |i| i.rows[2].ticket.sequence = 4,
        |i| i.header.last_ticket = 2,
    ] { reject_mutation(change, Reject::Order); }
    for change in [
        (|i: &mut Image| i.header.writer.instance += 1) as fn(&mut Image),
        |i| i.header.writer.generation = 0,
        |i| i.issued[1].1.generation += 1,
        |i| i.rows[0].ticket.request.owner.generation += 1,
        |i| i.rows[0].ticket.operation = 5,
        |i| i.rows[0].original.sequence = 2,
        |i| i.rows[1].ticket.request.scope += 1,
        |i| i.rows[1].ticket.request.versions.price += 1,
        |i| i.rows[1].ticket.request.versions.rate += 1,
        |i| i.rows[1].ticket.request.versions.budget += 1,
        |i| i.rows[1].ticket.bound += 1,
        |i| i.rows[2].ticket.action = Action::Final(Proof { prior: 1, ..AUTHORIZED }),
    ] { reject_mutation(change, Reject::Binding); }
    reject_mutation(|i| i.header.reservations += 1, Reject::Count);
}

#[test]
fn f13_gaps_in_tickets_are_not_gaps_in_the_issuer() {
    let make = || {
        let mut m = fixture(579);
        let t = m.submit_reservation(Request { input: 129, ..NEXT }).unwrap();
        assert_eq!(m.write(t, None), Err(Error::Refused(Reason::Limit(Limit::Day))));
        let t = m.submit_reservation(R).unwrap();
        publish(&mut m, t);
        export(&m)
    };
    let h = History { catalog: book(579).catalog, ..archive() };
    let v = inspect(&make(), &h, &[], &Witness(make())).unwrap();
    assert_eq!((v.header.revision, v.header.last_ticket, v.header.last_id), (1, 2, 8));
    assert_eq!(one(&v).original.sequence, 1);
    reject_mutation(|f| f.header.last_id -= 1, Reject::Order);
    reject_mutation(|f| f.issued[2].0 = 2, Reject::Binding);
    reject_mutation(|f| f.rows[1].ticket.operation = 9, Reject::Binding);
    reject_mutation(|f| f.issued[0].1.instance = 0, Reject::Binding);
}

#[test]
fn f14_f15_recompute_usage_indices_buckets_and_receipts() {
    for change in [
        (|i: &mut Image| i.totals.days[0].1 = 0) as fn(&mut Image),
        |i| i.totals.months[0].1 = 579,
        |i| i.totals.traffic[0].1.requests += 1,
        |i| i.totals.traffic[0].1.input -= 1,
        |i| i.totals.traffic[0].1.output += 1,
        |i| i.totals.traffic.clear(),
        |i| i.totals.months.push(((2, 1), 0)),
        |i| i.rows[2].before -= 1,
        |i| i.rows[2].after += 1,
        |i| i.rows[0].original.extra_cap = 1,
        |i| { i.rows[0].ticket.bound = 578; i.rows[0].original.amount = 578; },
    ] { reject_mutation(change, Reject::Accounting); }
    for change in [
        (|u: &mut Report| u.exceeded = true) as fn(&mut Report),
        |u| u.estimate = 146,
        |u| u.total_writes = Some(0),
        |u| u.reasoning = 11,
        |u| u.input[0] += 1,
    ] {
        reject_mutation(|i| {
            let Action::Usage(u) = &mut i.rows[1].ticket.action else { unreachable!() };
            change(u);
        }, Reject::Usage);
    }
    // A report can only follow its exact reservation.
    reject_mutation(|i| {
        i.rows[0].ticket.action = i.rows[1].ticket.action;
        i.header.reservations = 0;
    }, Reject::Count);
    let mut orphan = export(&adjusted(MAX));
    orphan.rows[1].ticket.request = NEXT;
    orphan.rows[1].original.request = NEXT;
    let mut h = archive();
    h.reservations.push((NEXT, sample(0, 0)));
    assert_eq!(inspect(&orphan, &h, &[AUTHORIZED], &Witness(export(&adjusted(MAX)))),
        Err(Reject::Binding));
}

#[test]
fn f16_numeric_representation_is_separate_from_domain_validity() {
    let mut f = export(&reserved(MAX));
    f.header.last_id = u64::MAX;
    f.rows[0].original.amount = u128::MAX;
    let trial = store(&encode(&f).unwrap());
    let mut bytes = [0; FILE_LIMIT + 1];
    let raw = read_bounded(trial.open().unwrap(), &mut bytes).unwrap();
    assert_eq!(decode(raw, &mut BudgetLeft(HEAP_LIMIT)).unwrap(), f);
    let w = Witness(export(&reserved(MAX)));
    assert_eq!(review(trial.open().unwrap(), &archive(), &[], &w), Err(Reject::Order));
    let mut f = export(&reserved(MAX));
    let q = Request { input: MAX, ..R };
    f.rows[0].ticket.request = q;
    f.rows[0].original.request = q;
    let h = History { reservations: vec![(q, sample(0, 0))], ..archive() };
    assert_eq!(inspect(&f, &h, &[], &w), Err(Reject::Arithmetic));
    reject_mutation(|f| {
        let Action::Usage(u) = &mut f.rows[1].ticket.action else { unreachable!() };
        u.input[0] = MAX;
    }, Reject::Arithmetic);
    assert!(matches!(Rate::new(1, 0), Err(CostError::ZeroDenominator)));
    assert!(u16::try_from(usize::MAX).is_err());
}

fn from_bytes(bytes: &[u8]) -> Check<Image> {
    let mut buffer = [0; FILE_LIMIT + 1];
    let trial = store(bytes);
    decode(read_bounded(trial.open()?, &mut buffer)?, &mut BudgetLeft(HEAP_LIMIT))
}

#[test]
fn f17_f18_exact_limits_and_first_excess() {
    let f = full();
    let bytes = encode(&f).unwrap();
    assert_eq!((bytes.len(), f.rows.len(), f.issued.len()), (FILE_LIMIT, ITEMS, ITEMS));
    assert_eq!(f.totals.days.len(), ATTEMPTS);
    assert_eq!(f.totals.months.len(), ATTEMPTS);
    assert_eq!(f.totals.traffic.len(), ATTEMPTS);
    let mut longest = Vec::new();
    f.rows[1].put(&mut longest);
    assert_eq!(longest.len(), FRAME);
    let trial = store(&bytes);
    let mut buf = [0; FILE_LIMIT + 1];
    let raw = read_bounded(trial.open().unwrap(), &mut buf).unwrap();
    let mut mem = BudgetLeft(HEAP_LIMIT);
    let decoded = decode(raw, &mut mem).unwrap();
    assert_eq!(decoded, f);
    rebuild(&decoded, &periods(), &mut mem).unwrap();
    assert_eq!(mem.0, 0);
    println!("fixture limits in bytes: file={FILE_LIMIT}, frame={FRAME}, vector payloads={HEAP_LIMIT}");
    assert_eq!(mem.vector::<u8>(1), Err(Reject::Memory));
    let mut short = BudgetLeft(HEAP_LIMIT - 1);
    let decoded = decode(raw, &mut short).unwrap();
    assert_eq!(rebuild(&decoded, &periods(), &mut short), Err(Reject::Memory));
    assert_eq!(BudgetLeft(HEAP_LIMIT).vector::<u128>(usize::MAX), Err(Reject::Memory));
    assert_eq!(take(&mut &raw[..], usize::MAX), Err(Reject::Truncated));

    // A length cannot trigger allocation before all its bytes are available.
    let mut mem = BudgetLeft(HEAP_LIMIT);
    let partial: &[u8] = &[0, 1, 0, 24, 0];
    assert_eq!(read_section::<Issued>(&mut &partial[..], ITEMS, &mut mem), Err(Reject::Truncated));
    assert_eq!(mem.0, HEAP_LIMIT);
    for offset in [62, 62 + 2 + ITEMS * 26] {
        let mut excess = bytes.clone();
        excess[offset..offset + 2].copy_from_slice(&9u16.to_be_bytes());
        assert_eq!(from_bytes(&excess), Err(Reject::Count));
    }
    let mut excess = bytes.clone();
    let day_count = 62 + 2 + ITEMS * 26 + 2 + 3 * 356 + 3 * 502 + 2 * 500;
    excess[day_count..day_count + 2].copy_from_slice(&4u16.to_be_bytes());
    assert_eq!(from_bytes(&excess), Err(Reject::Count));
    excess = bytes.clone();
    excess[64..66].copy_from_slice(&501u16.to_be_bytes());
    assert_eq!(from_bytes(&excess), Err(Reject::Size));
    excess = bytes;
    excess.push(0);
    assert_eq!(from_bytes(&excess), Err(Reject::Size));
    excess.extend_from_slice(&[0; 64]);
    let mut source = store(&excess).open().unwrap();
    assert_eq!(read_bounded(&mut source, &mut buf), Err(Reject::Size));
    use std::io::Seek;
    assert_eq!(source.stream_position().unwrap(), (FILE_LIMIT + 1) as u64);
}

#[test]
fn f17_reject_partial_unknown_or_surplus_bytes() {
    let bytes = encode(&export(&reported(MAX))).unwrap();
    for cut in 0..bytes.len() {
        assert!(decode(&bytes[..cut], &mut BudgetLeft(HEAP_LIMIT)).is_err());
    }
    assert_eq!(from_bytes(&bytes[..bytes.len() - 1]), Err(Reject::Truncated));
    let action = 62 + 2 + ITEMS * 26 + 2 + 2 + 104 + 8;
    // Magic, schema, unit, Action and optional conflict tag.
    for at in [0, 4, 5, action, bytes.len() - 1] {
        let mut bad = bytes.clone();
        bad[at] = 0xff;
        assert_eq!(from_bytes(&bad), Err(Reject::Format));
    }
    let mut bad = bytes.clone();
    bad.push(0);
    assert_eq!(from_bytes(&bad), Err(Reject::Format));
    let mut oversized_id = bytes;
    oversized_id[65] = 25;
    oversized_id.insert(66 + 24, 0);
    assert_eq!(from_bytes(&oversized_id), Err(Reject::Format));
}

#[test]
fn f18_missing_read_failure_and_exclusive_create() {
    struct Fault(io::Take<File>);
    impl Read for Fault {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if self.0.limit() == 0 { return Err(io::ErrorKind::Other.into()); }
            self.0.read(bytes)
        }
    }
    let mut trial = Trial::new();
    assert!(matches!(trial.open(), Err(Reject::Io)));
    let bytes = encode(&export(&reserved(MAX))).unwrap();
    trial.write(&bytes).unwrap();
    assert_eq!(trial.write(&[]).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    let mut buf = [0; FILE_LIMIT + 1];
    let mut fault = Fault(trial.open().unwrap().take(128));
    assert_eq!(read_bounded(&mut fault, &mut buf), Err(Reject::Io));
    assert_eq!(fault.0.limit(), 0);
    assert_eq!(read_bounded(trial.open().unwrap(), &mut buf).unwrap(), bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for entry in [trial.dir.metadata().unwrap(), trial.open().unwrap().metadata().unwrap()] {
            assert_eq!(entry.permissions().mode() & 0o077, 0);
        }
    }
}

#[test]
fn f19_f20_f21_continuity_is_conditional_and_not_accounting() {
    let trial = store(&encode(&export(&reserved(MAX))).unwrap());
    let h = archive();
    assert_eq!(review(trial.open().unwrap(), &h, &[], &Witness(export(&reported(MAX)))),
        Err(Reject::Continuity));
    let mut later = reserved(MAX);
    later.book.issue().unwrap();
    assert_eq!(later.journal.revision, 1);
    assert_eq!(review(trial.open().unwrap(), &h, &[], &Witness(export(&later))),
        Err(Reject::Continuity));

    // A jointly rolled-back pair can match. It cannot authorize anything.
    let old = Witness(export(&reserved(MAX)));
    let matches = review(trial.open().unwrap(), &h, &[], &old).unwrap();
    check_lock(&matches);
    assert_eq!(matches.header.revision, 1);

    let corrupt = || {
        let mut f = export(&reserved(MAX));
        f.totals.days[0].1 = 578;
        f
    };
    let witness = Witness(corrupt());
    let file = corrupt();
    assert_eq!(file, witness.0);
    assert_eq!(inspect(&file, &h, &[], &witness), Err(Reject::Accounting));
}

#[test]
fn f22_original_period_scope_and_rate_survive_later_writes() {
    let v = inspect(&full(), &periods(), &PAIR, &Witness(full())).unwrap();
    check_lock(&v);
    assert!(v.outstanding());
    assert_eq!((v.header.revision, v.header.reservations, v.verified_adjustments), (8, 3, 2));
    let a = &v.verified;
    assert_eq!(a.totals.days, [((1, 0), 150), ((1, 31), 200), ((2, 60), 579)]);
    assert_eq!(a.totals.months, [((1, 1), 150), ((1, 2), 200), ((2, 3), 579)]);
    let rate = Traffic { requests: 1, input: 128, output: 64 };
    assert_eq!(a.totals.traffic, [((1, 1, 0), rate), ((1, 1, 1), rate), ((2, 1, 2), rate)]);
    assert_eq!(a.positions[0].hold(), 600);
    assert_eq!(a.positions[1].hold(), 579);

    // Also exercise cumulative limits within a single period.
    let same_day = || {
        let mut m = adjusted(MAX);
        let t = m.submit_reservation(NEXT).unwrap();
        publish(&mut m, t);
        export(&m)
    };
    let h = History { reservations: vec![(R, sample(0, 0)), (NEXT, sample(0, 0))], ..archive() };
    let w = Witness(same_day());
    let ledger = inspect(&same_day(), &h, &[AUTHORIZED], &w).unwrap().verified;
    assert_eq!(ledger.totals.days, [((1, 0), 729)]);
    assert_eq!(ledger.totals.months, [((1, 1), 729)]);
    assert_eq!(ledger.totals.traffic[0].1, Traffic { requests: 2, input: 256, output: 128 });
    for limit in 0..6 {
        let mut policy = book(MAX).catalog;
        let b = &mut policy.budgets.0.get_mut(&(1, 1)).unwrap().0;
        let rate = &mut policy.rates.0.get_mut(&(1, 1)).unwrap().0.limits;
        match limit {
            0 => b.request = 578,
            1 => b.day = 728,
            2 => b.month = 728,
            3 => rate.requests = 1,
            4 => rate.input = 255,
            _ => rate.output = 127,
        }
        let bad = History { catalog: policy, reservations: h.reservations.clone() };
        assert_eq!(inspect(&same_day(), &bad, &[AUTHORIZED], &w), Err(Reject::Policy));
    }
}

#[test]
fn f23_historical_policy_only() {
    let w = Witness(export(&reported(MAX)));
    let file = export(&reported(MAX));
    let mut historical = archive();
    let catalog = &mut historical.catalog;
    catalog.prices.0.get_mut(&(1, 1, 1)).unwrap().1 = DAY;
    catalog.budgets.0.get_mut(&(1, 1)).unwrap().1 = DAY;
    catalog.rates.0.get_mut(&(1, 1)).unwrap().1 = DAY;
    catalog.selected.insert((1, 1), Versions { price: 2, budget: 2, rate: 2 });
    let now = 2 * DAY;
    assert!(catalog.prices.current((1, 1, 1), now).is_err());
    assert_eq!(one(&inspect(&file, &historical, &[], &w).unwrap()).estimate(), 145);

    for field in 0..8 {
        let mut h = archive();
        let c = &mut h.catalog;
        match field {
            0 => c.prices.0.clear(),
            1 => c.budgets.0.clear(),
            2 => c.rates.0.clear(),
            3 => c.prices.0.get_mut(&(1, 1, 1)).unwrap().1 = 0,
            4 => c.rates.0.get_mut(&(1, 1)).unwrap().0.window.width += 1,
            5 => h.reservations.clear(),
            6 => h.reservations[0].1 = sample(31 * DAY, 0),
            _ => h.reservations[0].1 = sample(0, 10),
        }
        assert_eq!(inspect(&file, &h, &[], &w), Err(Reject::Policy));
    }
    let mut bad = archive();
    bad.catalog.prices.0.get_mut(&(1, 1, 1)).unwrap().0.output = Some(Rate::new(5, 1).unwrap());
    assert_eq!(inspect(&file, &bad, &[], &w), Err(Reject::Accounting));
}

#[cfg(target_os = "macos")]
mod update;
