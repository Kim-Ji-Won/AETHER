//! #84. One macOS writer, then an unrelated reader. The OS stays up.
//! Sync barriers, relay delivery and recovery evidence are separate observations.
use super::*;
use std::path::Path;

mod process;
mod locking;
use self::process::*;

const S1: u8 = 1;
const S2: u8 = 2;
const PREFIX: u8 = 21;
const S3: u8 = 3;
const S4: u8 = 4;
const S5: u8 = 5;
const S6: u8 = 6;
const S7: u8 = 7;
const STEPS: [u8; 8] = [S1, S2, PREFIX, S3, S4, S5, S6, S7];

// A closed catalog ID plus explicit historical samples. Never select current
// terms, reconstruct a witness from disk or send the interruption point to a reader.
record!(Sample { utc, tick, epoch, continuous });

struct Evidence {
    history: History,
    proofs: Vec<Proof>,
    a: Witness,
    b: Witness,
}

impl Evidence {
    fn send(&self, pipe: &mut Channel) -> TestResult<()> {
        self.transmit(|tag, bytes| pipe.send(tag, bytes))
    }

    fn transmit(&self, mut send: impl FnMut(Tag, &[u8]) -> TestResult<()>) -> TestResult<()> {
        let mut bytes = vec![1]; // immutable book(MAX) catalog in this exact test binary
        ensure(self.history.reservations.len() <= ATTEMPTS && self.proofs.len() <= ATTEMPTS)?;
        bytes.push(self.history.reservations.len() as u8);
        for entry in &self.history.reservations { entry.put(&mut bytes); }
        bytes.push(self.proofs.len() as u8);
        for proof in &self.proofs { proof.put(&mut bytes); }
        send(Tag::Context, &bytes)?;
        send(Tag::First, &encode(&self.a.0)?)?;
        send(Tag::Second, &encode(&self.b.0)?)
    }

    fn receive(pipe: &mut Channel) -> TestResult<Self> {
        let bytes = pipe.receive(Tag::Context)?;
        let mut b = bytes.as_slice();
        ensure(u8::get(&mut b)? == 1)?;
        let mut history = History { catalog: book(MAX).catalog, reservations: vec![] };
        let n = count(u8::get(&mut b)? as u16, ATTEMPTS)?;
        for _ in 0..n { history.reservations.push(Wire::get(&mut b)?); }
        let n = count(u8::get(&mut b)? as u16, ATTEMPTS)?;
        let mut proofs = Vec::new();
        for _ in 0..n { proofs.push(Proof::get(&mut b)?); }
        ensure(b.is_empty())?;
        let mut witness = |tag| -> TestResult<Witness> {
            Ok(Witness(decode(&pipe.receive(tag)?, &mut BudgetLeft(HEAP_LIMIT))?))
        };
        Ok(Self { history, proofs, a: witness(Tag::First)?, b: witness(Tag::Second)? })
    }
}

// A recovery result has no execution or storage authority. Reuse the existing
// lock and bucket assertions in the child before returning the observations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Audit {
    header: Header,
    original: Record,
    estimate: Option<u128>,
    billed: Option<u128>,
    effective: u128,
    hold: u128,
    exceeded: bool,
    outstanding: bool,
    adjustments: u8,
}
record!(Audit { header, original, estimate, billed, effective, hold, exceeded, outstanding, adjustments });

type Finding = Result<Audit, u8>;

fn rejected(reason: Reject) -> Finding { Err(reason as u8) }

fn inspect_live(e: &Evidence, w: &Witness) -> Check<Audit> {
    let f = open(Path::new(LIVE)).map_err(|_| Reject::Io)?;
    let v = review(f, &e.history, &e.proofs, w)?;
    let p = one(&v);
    require(!v.conflict_locked() && v.cap_locked() == p.exceeded(), Reject::Conflict)?;
    Ok(Audit {
        header: v.header, original: p.original, estimate: p.usage.map(|(_, u)| u.estimate),
        billed: p.billed.map(|(_, b)| b), effective: p.effective(), hold: p.hold(),
        exceeded: v.cap_locked(), outstanding: v.outstanding(), adjustments: v.verified_adjustments as u8,
    })
}

fn reader(pipe: &mut Channel) -> TestResult<()> {
    let e = Evidence::receive(pipe)?;
    for w in [&e.a, &e.b] {
        let mut bytes = vec![];
        match inspect_live(&e, w) {
            Ok(audit) => { bytes.push(1); audit.put(&mut bytes); }
            Err(r) => { bytes.extend_from_slice(&[0, r as u8]); }
        }
        pipe.send(Tag::Review, &bytes)?;
    }
    pipe.send(Tag::End, &[])
}

fn finding(bytes: &[u8]) -> TestResult<Finding> {
    let mut b = bytes;
    let r = match u8::get(&mut b)? {
        0 => Err(u8::get(&mut b)?),
        1 => Ok(Audit::get(&mut b)?),
        _ => return Err(Fault::Protocol),
    };
    ensure(b.is_empty())?;
    Ok(r)
}

fn reopen(area: &mut Area, e: &Evidence) -> [Finding; 2] {
    let mut peer = Peer::spawn(area, Role::Reader).unwrap();
    e.send(&mut peer.pipe).unwrap();
    let results = std::array::from_fn(|_| {
        let bytes = peer.pipe.receive(Tag::Review).unwrap();
        finding(&bytes).unwrap()
    });
    assert!(peer.pipe.receive(Tag::End).unwrap().is_empty());
    peer.finish().unwrap();
    println!("G5 reader reaped; two independent reviews");
    results
}

// Save identity is not a journal Receipt. The test run namespace and the
// current receiver do not replace the historical writer in the image.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    test_epoch: u64,
    writer: u64,
    receiver: Owner,
    operation: u64,
    sequence: u64,
    slot: u8,
    prior: u64,
    revision: u64,
    historical: Owner,
    epoch: u64,
    attempt: u64,
    accounting_op: u64,
    ticket_sequence: u64,
    versions: Versions,
    length: u16,
}
record!(Key { test_epoch, writer, receiver, operation, sequence, slot, prior, revision,
    historical, epoch, attempt, accounting_op, ticket_sequence, versions, length });

#[derive(Clone, PartialEq, Eq)]
struct SaveRequest {
    key: Key,
    previous: Vec<u8>,
    target: Vec<u8>,
}

impl SaveRequest {
    fn new(a: &Image, b: &Image) -> Self {
        let target = encode(b).unwrap();
        let t = b.rows.last().unwrap().ticket;
        let key = Key {
            test_epoch: 0, writer: 0, receiver: Owner { instance: 0, generation: 0 },
            operation: 301, sequence: 1, slot: 1,
            prior: a.header.revision, revision: b.header.revision,
            historical: b.header.writer, epoch: b.header.epoch, attempt: t.request.attempt,
            accounting_op: t.operation, ticket_sequence: t.sequence, versions: t.request.versions,
            length: u16::try_from(target.len()).unwrap(),
        };
        Self { key, previous: encode(a).unwrap(), target }
    }

    // Bind once per actual writer, even when comparing cuts of one fixture.
    fn bind(&mut self, run: u64) {
        self.key.test_epoch = run;
        self.key.writer = 100 + run;
        self.key.receiver = Owner { instance: 200 + run, generation: run };
    }

    fn validate(&self, e: &Evidence) -> Check<()> {
        let k = self.key;
        require(k.test_epoch != 0 && k.writer != 0 && k.receiver.instance != 0
            && k.receiver.generation != 0 && k.operation != 0 && k.sequence != 0 && k.slot == 1,
            Reject::Binding)?;
        let a = &e.a.0;
        let mut mem = BudgetLeft(HEAP_LIMIT);
        let b = decode(&self.target, &mut mem)?;
        let t = b.rows.last().ok_or(Reject::Order)?.ticket;
        require(k.prior == a.header.revision && k.prior.checked_add(1) == Some(k.revision)
            && k.revision == b.header.revision && t.prior == k.prior
            && b.rows.len() == a.rows.len() + 1 && b.rows.starts_with(&a.rows)
            && b.issued.starts_with(&a.issued) && t.sequence > a.header.last_ticket
            && t.sequence == b.header.last_ticket && k.ticket_sequence == t.sequence,
            Reject::Order)?;
        require(a.header.writer == b.header.writer && a.header.epoch == b.header.epoch
            && a.header.reservations == b.header.reservations && t.request == R
            && a.conflict.is_none() && b.conflict.is_none() && k.historical == b.header.writer
            && k.epoch == b.header.epoch && k.attempt == t.request.attempt
            && k.accounting_op == t.operation && k.versions == t.request.versions
            && k.length as usize == self.target.len() && self.target == encode(&b)?
            && self.previous == encode(a)?, Reject::Binding)?;
        rebuild(&b, &e.history, &mut mem)?;
        check_adjustments(&b.rows, &e.proofs)?;
        require(b == e.b.0, Reject::Continuity)
    }
}

#[derive(Clone)]
struct SaveAck {
    key: Key,
    completed: u8,
    target: Vec<u8>,
}

impl SaveAck {
    fn frame(&self) -> Vec<u8> {
        let mut bytes = vec![self.completed];
        self.key.put(&mut bytes);
        bytes.extend_from_slice(&self.target);
        bytes
    }

    fn parse(mut bytes: &[u8]) -> Check<Self> {
        let completed = u8::get(&mut bytes)?;
        let key = Key::get(&mut bytes)?;
        require(bytes.len() == key.length as usize && bytes.len() <= FILE_LIMIT, Reject::Size)?;
        Ok(Self { key, completed, target: bytes.to_vec() })
    }

    fn matches(&self, r: &SaveRequest) -> bool {
        self.completed == S6 && self.key == r.key && self.target.len() == self.key.length as usize
            && self.target == r.target
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase { Pending, Barriers, Emitted, Seen, Unknown }

// Exactly one physical submission per slot. This observer has no Lifecycle,
// retry, adjustment or unlock API. Losing delivery fences even a valid late ACK.
#[derive(Clone, Default)]
struct Slot {
    save: Option<(SaveRequest, Phase)>,
    observations: u8,
}

impl Slot {
    fn submit(&mut self, request: &SaveRequest) -> TestResult<bool> {
        if let Some((existing, _)) = &self.save {
            ensure(existing == request)?;
            return Ok(false);
        }
        self.save = Some((request.clone(), Phase::Pending));
        Ok(true)
    }

    fn phase(&self) -> Phase { self.save.as_ref().unwrap().1 }

    fn transition(&mut self, from: Phase, next: Phase) {
        let (_, phase) = self.save.as_mut().unwrap();
        assert_eq!(*phase, from);
        *phase = next;
    }

    fn observe(&mut self, ack: &SaveAck) -> bool {
        let Some((req, Phase::Emitted)) = &self.save else { return false };
        if !ack.matches(req) { return false; }
        self.transition(Phase::Emitted, Phase::Seen);
        self.observations += 1;
        true
    }

    fn lose(&mut self) {
        let (_, phase) = self.save.as_mut().unwrap();
        assert_ne!(*phase, Phase::Seen);
        *phase = Phase::Unknown;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Injection {
    None, Write, Misread, FileSync, BeforeRename, AfterRename, DirSync, LostSync, TornAck,
}

impl Injection {
    fn parse(tag: u8) -> TestResult<Self> {
        use Injection::*;
        [None, Write, Misread, FileSync, BeforeRename, AfterRename, DirSync, LostSync, TornAck]
            .into_iter().find(|v| *v as u8 == tag).ok_or(Fault::Protocol)
    }
}

// An injected I/O error is not a failed system call. Real errors preserve kind/errno.
fn step(inject: bool, run: impl FnOnce() -> io::Result<()>) -> TestResult<()> {
    if inject { return Err(Fault::Injected); }
    Ok(run()?)
}

fn verify_file(name: &str, bytes: &[u8], evidence: &Evidence, w: &Witness, misread: bool)
    -> TestResult<Id>
{
    let path = Path::new(name);
    let f = open(path)?;
    let identity = regular(&f)?;
    let mut buf = [0; FILE_LIMIT + 1];
    let len = read_bounded(f, &mut buf)?.len();
    if misread { buf[0] ^= 1; }
    require(&buf[..len] == bytes, Reject::Binding)?;
    let again = open(path)?;
    ensure(regular(&again)? == identity)?;
    let v = review(again, &evidence.history, &evidence.proofs, w)?;
    check_lock(&v);
    Ok(identity)
}

// Count at the actual mutation sites, independently of the supervisor's stage trace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Activity {
    entered: u8, created: u8, writes: u8, synced: u8, renamed: u8, dir_synced: u8, emitted: u8,
}
record!(Activity { entered, created, writes, synced, renamed, dir_synced, emitted });

fn replace(pipe: &mut Channel, parent: File, request: SaveRequest, e: Evidence, fault: Injection,
           activity: &mut Activity)
    -> TestResult<()>
{
    let old = || verify_file(LIVE, &request.previous, &e, &e.a, false);
    let next = |name, misread| verify_file(name, &request.target, &e, &e.b, misread);
    activity.entered += 1;
    let original = old()?;
    request.validate(&e)?;
    pipe.pause(S1, ZERO)?;

    let mut f = create(Path::new(NEXT_FILE))?;
    activity.created += 1;
    let pending = regular(&f)?;
    ensure(pending.0 == original.0 && pending != original)?;
    pipe.pause(S2, pending)?;

    let (head, tail) = request.target.split_at(128);
    f.write_all(head)?;
    activity.writes += 1;
    pipe.pause(PREFIX, ZERO)?;
    step(fault == Injection::Write, || f.write_all(tail))?;
    activity.writes += 1;
    ensure(next(NEXT_FILE, fault == Injection::Misread)? == pending)?;
    pipe.pause(S3, ZERO)?;

    step(fault == Injection::FileSync, || f.sync_all())?;
    activity.synced += 1;
    drop(f);
    ensure(old()? == original && next(NEXT_FILE, false)? == pending)?;
    pipe.pause(S4, ZERO)?;

    // The supervisor sees the return boundary. The owner gets the same
    // indeterminate result in both notification-loss cases.
    if fault == Injection::BeforeRename { return Err(Fault::Lost); }
    fs::rename(NEXT_FILE, LIVE)?;
    activity.renamed += 1;
    ensure(next(LIVE, false)? == pending)?;
    ensure(matches!(fs::symlink_metadata(NEXT_FILE), Err(x) if x.kind() == io::ErrorKind::NotFound))?;
    pipe.pause(S5, ZERO)?;
    if fault == Injection::AfterRename { return Err(Fault::Lost); }

    step(fault == Injection::DirSync, || parent.sync_all())?;
    activity.dir_synced += 1;
    if fault == Injection::LostSync { return Err(Fault::Lost); }
    ensure(next(LIVE, false)? == pending)?;
    pipe.pause(S6, ZERO)?;

    let ack = SaveAck { key: request.key, completed: S6, target: request.target };
    if fault == Injection::TornAck { return pipe.cut_ack(&ack.frame()); }
    pipe.send(Tag::Ack, &ack.frame())?;
    activity.emitted += 1;
    pipe.pause(S7, ZERO)
}

fn submission(pipe: &mut Channel, run: u64) -> TestResult<(Evidence, SaveRequest, Injection)> {
    let e = Evidence::receive(pipe)?;
    let bytes = pipe.receive(Tag::Request)?;
    let mut b = bytes.as_slice();
    let fault = Injection::parse(u8::get(&mut b)?)?;
    let key = Key::get(&mut b)?;
    ensure(b.is_empty() && key.test_epoch == run && key.writer == 100 + run
        && key.receiver == Owner { instance: 200 + run, generation: run })?;
    let previous = pipe.receive(Tag::Previous)?;
    let target = pipe.receive(Tag::Target)?;
    let r = SaveRequest { key, previous, target };
    Ok((e, r, fault))
}

fn writer(pipe: &mut Channel, parent: File, run: u64) -> TestResult<()> {
    let (e, r, fault) = submission(pipe, run)?;
    match replace(pipe, parent, r, e, fault, &mut Activity::default()) {
        Ok(()) if fault == Injection::TornAck => Ok(()), // EOF inside the frame
        Ok(()) => pipe.send(Tag::End, &[]),
        // A broken control channel is not a storage refusal with a clean exit.
        Err(e @ (Fault::Protocol | Fault::Deadline | Fault::Exit)) => Err(e),
        Err(reason) => pipe.send(Tag::End, format!("{reason:?}").as_bytes()),
    }
}

// Parent-only scenarios. The child gets no cut, expected rejection or correct answer.
#[derive(Debug)]
enum Route {
    Complete,
    Kill(u8),
    KillAfterSeen,
    RejectBefore(u8, Fault),
    Inject(Injection),
    MutateDelivery,
}

fn plan(route: &Route) -> (Injection, Option<u8>, Option<Fault>) {
    use Injection as I;
    // First step we must NOT receive, and the required rejection.
    match route {
        Route::RejectBefore(s, _) => (I::None, Some(*s), None),
        Route::Inject(i) => match i {
            I::Write => (*i, Some(S3), Some(Fault::Injected)),
            I::Misread => (*i, Some(S3), Some(Fault::Invalid(Reject::Binding))),
            I::FileSync => (*i, Some(S4), Some(Fault::Injected)),
            I::BeforeRename => (*i, Some(S5), Some(Fault::Lost)),
            I::AfterRename | I::LostSync => (*i, Some(S6), Some(Fault::Lost)),
            I::DirSync => (*i, Some(S6), Some(Fault::Injected)),
            I::TornAck => (*i, Some(S7), None),
            I::None => unreachable!(),
        },
        _ => (I::None, None, None),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Trace {
    last: u8,
    published: bool,
    barriers: bool,
    emitted: u8,
    observed: u8,
    owner: Phase,
    killed: bool,
}

fn begin<'a>(area: &'a mut Area, e: &Evidence, r: &SaveRequest, fault: Injection)
    -> TestResult<Peer<'a>>
{
    let mut peer = Peer::spawn(area, Role::Writer)?;
    e.send(&mut peer.pipe)?;
    let mut req = vec![fault as u8];
    r.key.put(&mut req);
    peer.pipe.send(Tag::Request, &req)?;
    peer.pipe.send(Tag::Previous, &r.previous)?;
    peer.pipe.send(Tag::Target, &r.target)?;
    Ok(peer)
}

fn supervise(area: &mut Area, e: &Evidence, r: &SaveRequest, route: Route) -> TestResult<Trace> {
    let mut bound = r.clone();
    bound.bind(area.writer_epoch());
    let r = &bound;
    let mut owner = Slot::default();
    ensure(owner.submit(r)? && !owner.submit(r)?)?;
    let (fault, stop_before, injected) = plan(&route);
    let mut peer = begin(area, e, r, fault)?;
    let mut last = 0;
    let mut relay = None;
    let mut killed = false;

    for stage in STEPS {
        if stop_before == Some(stage) {
            if fault == Injection::TornAck {
                assert!(matches!(peer.pipe.receive(Tag::Ack),
                    Err(Fault::Io(io::ErrorKind::UnexpectedEof, _))));
            } else {
                let expected = match &route {
                    Route::RejectBefore(_, why) => why,
                    _ => injected.as_ref().unwrap(),
                };
                let actual = peer.pipe.receive(Tag::End)?;
                assert_eq!(actual, format!("{expected:?}").as_bytes());
            }
            break;
        }
        if stage == S7 {
            let ack = SaveAck::parse(&peer.pipe.receive(Tag::Ack)?)?;
            ensure(ack.matches(r) && relay.is_none())?;
            relay = Some(ack);
            owner.transition(Phase::Barriers, Phase::Emitted);
        }
        peer.reached(stage)?;
        last = stage;
        if stage == S6 { owner.transition(Phase::Pending, Phase::Barriers); }
        if matches!(route, Route::Kill(cut) if cut == stage) {
            killed = true;
            break;
        }
        if stage == S7 {
            let ack = relay.as_ref().unwrap();
            if matches!(route, Route::MutateDelivery) { challenge(&mut owner, r, ack); }
            assert_eq!(owner.observations, 0);
            assert!(owner.observe(ack)); // S8
            assert!(!owner.observe(ack));
            if matches!(route, Route::KillAfterSeen) {
                killed = true;
                break; // writer still waiting for S7 Continue
            }
        }
        peer.resume(stage)?;
    }
    if killed {
        peer.interrupt()?;
    } else {
        if stop_before.is_none() { ensure(peer.pipe.receive(Tag::End)?.is_empty())?; }
        peer.finish()?;
    }
    if owner.phase() != Phase::Seen { owner.lose(); }
    ensure(!owner.submit(r)?)?;
    let trace = Trace {
        last, published: matches!(last, S5 | S6 | S7), barriers: matches!(last, S6 | S7),
        emitted: u8::from(relay.is_some()), observed: owner.observations, owner: owner.phase(), killed,
    };
    println!("G5 writer reaped {route:?} {trace:?}");
    Ok(trace) // drop relay and owner before any reader is even started
}

fn challenge(owner: &mut Slot, r: &SaveRequest, ack: &SaveAck) {
    let reject = |slot: &mut Slot, bad: &SaveAck| {
        let pending = slot.save.clone();
        assert!(!slot.observe(bad) && slot.save == pending && slot.observations == 0);
    };
    macro_rules! change {
        ($($field:ident).+) => {{
            let mut bad = ack.clone();
            bad.$($field).+ += 1;
            reject(owner, &bad);
        }};
    }
    change!(key.test_epoch);
    change!(key.writer);
    change!(key.receiver.instance);
    change!(key.receiver.generation);
    change!(key.operation);
    change!(key.sequence);
    change!(key.slot);
    change!(key.prior);
    change!(key.revision);
    change!(key.historical.instance);
    change!(key.historical.generation);
    change!(key.epoch);
    change!(key.attempt);
    change!(key.accounting_op);
    change!(key.ticket_sequence);
    change!(key.versions.price);
    change!(key.versions.budget);
    change!(key.versions.rate);
    change!(key.length);
    change!(completed);
    let mut other = ack.clone();
    other.target = encode(&report_image(HIGH, false)).unwrap();
    assert!(other.target != r.target && other.target.len() == r.target.len());
    reject(owner, &other);
    let changed = SaveRequest { target: other.target, ..r.clone() };
    assert_eq!(owner.submit(&changed), Err(Fault::Protocol));
    let mut bytes = ack.frame();
    bytes.push(0);
    assert!(SaveAck::parse(&bytes).is_err());
    assert!(SaveAck::parse(&bytes[..bytes.len() - 2]).is_err());

    let mut stopped = owner.clone();
    stopped.lose();
    reject(&mut stopped, ack);
    let mut restarted = Slot::default();
    let mut fresh = r.clone();
    fresh.bind(r.key.test_epoch + 1);
    assert!(restarted.submit(&fresh).unwrap());
    restarted.transition(Phase::Pending, Phase::Barriers);
    restarted.transition(Phase::Barriers, Phase::Emitted);
    reject(&mut restarted, ack);
    let mut pending = Slot::default();
    let mut successor = r.clone();
    successor.key.operation += 1;
    assert!(pending.submit(&successor).unwrap());
    reject(&mut pending, ack);
    pending.transition(Phase::Pending, Phase::Barriers);
    pending.transition(Phase::Barriers, Phase::Emitted);
    reject(&mut pending, ack);
    reject(&mut Slot::default(), ack);
}

// The references and the save request come from distinct fixture runs.
// Only the supervisor knows which image must be visible at a particular cut.
struct Case {
    evidence: Evidence,
    live: Vec<u8>,
    request: SaveRequest,
}

impl Case {
    fn pair(make: impl Fn() -> (Image, Image), proofs: Vec<Proof>) -> Self {
        let (a, b) = make();
        let evidence = Evidence { history: archive(), proofs, a: Witness(a), b: Witness(b) };
        let (old, new) = make();
        let request = SaveRequest::new(&old, &new);
        Self { evidence, live: encode(&old).unwrap(), request }
    }

    fn usage(u: Usage) -> Self {
        Self::pair(|| (export(&reserved(MAX)), report_image(u, false)), vec![])
    }

    fn settle(u: Usage) -> Self {
        Self::pair(|| (report_image(u, false), report_image(u, true)), vec![AUTHORIZED])
    }

    fn execute(&self, route: Route, last: u8, counts: (u8, u8)) -> [Finding; 2] {
        let mut area = Area::new();
        area.seed(LIVE, &self.live);
        area.matches(LIVE, Some(&self.live), false);
        let collision = matches!(route, Route::RejectBefore(S2, _));
        if collision { area.seed(NEXT_FILE, b"sentinel"); }
        let published = matches!(last, S5 | S6 | S7);
        let killed = matches!(route, Route::Kill(_) | Route::KillAfterSeen);
        let short = matches!(route, Route::Kill(PREFIX) | Route::Inject(Injection::Write));
        let t = supervise(&mut area, &self.evidence, &self.request, route).unwrap();
        assert_eq!(t, Trace {
            last, published, barriers: matches!(last, S6 | S7),
            emitted: counts.0, observed: counts.1, killed,
            owner: if counts.1 == 1 { Phase::Seen } else { Phase::Unknown },
        });
        let target = &self.request.target;
        let visible = if published { target } else { &self.live };
        let residue: Option<&[u8]> = match last {
            S1 if collision => Some(b"sentinel"),
            S2 => Some(&[]),
            PREFIX if short => Some(&target[..128]),
            PREFIX | S3 | S4 => Some(target),
            _ => None,
        };
        let verify = |area: &Area| {
            area.matches(LIVE, Some(visible), published);
            area.matches(NEXT_FILE, residue, true);
        };
        verify(&area);
        let reviews = reopen(&mut area, &self.evidence);
        verify(&area);
        area.cleanup().unwrap();
        reviews
    }

    fn run(&self, route: Route, last: u8, counts: (u8, u8)) -> Audit {
        let [a, b] = self.execute(route, last, counts);
        let (w, observed) = if matches!(last, S5 | S6 | S7) {
            assert_eq!(a, rejected(Reject::Continuity));
            (&self.evidence.b, b.unwrap())
        } else {
            // The latest witness still rejects. Never promote A to a current B.
            assert_eq!(b, rejected(Reject::Continuity));
            (&self.evidence.a, a.unwrap())
        };
        assert_eq!(observed.header, w.0.header);
        assert_eq!(observed.original, w.0.rows[0].original);
        assert_eq!((observed.header.reservations, observed.original.amount), (1, 579));
        assert_eq!(observed.outstanding, observed.billed.is_none());
        assert_eq!(observed.adjustments, u8::from(observed.billed.is_some()));
        observed
    }
}

fn check(v: Audit, estimate: Option<u128>, billed: Option<u128>, hold: u128, exceeded: bool) {
    assert_eq!((v.estimate, v.billed), (estimate, billed));
    assert_eq!((v.effective, v.hold, v.exceeded), (billed.unwrap_or(hold), hold, exceeded));
}

#[test]
fn u01_u09_u10_u11_c01_barriers_relay_and_owner_are_distinct() {
    let c = Case::usage(LOW);
    let normal = c.run(Route::Complete, S7, (1, 1));
    check(normal, Some(145), None, 579, false);
    assert_eq!(normal.hold - normal.estimate.unwrap(), 434);
    for (route, last, counts) in [
        (Route::Kill(S6), S6, (0, 0)),
        (Route::Kill(S7), S7, (1, 0)),
        (Route::Inject(Injection::TornAck), S6, (0, 0)),
        (Route::KillAfterSeen, S7, (1, 1)),
    ] {
        assert_eq!(c.run(route, last, counts), normal);
    }
}

#[test]
fn u02_reject_wrong_prior_bytes_policy_and_prefix_before_creation() {
    let deny = |why| Route::RejectBefore(S1, Fault::Invalid(why));
    let mut c = Case::usage(LOW);
    c.request.key.prior += 1;
    c.run(deny(Reject::Order), 0, (0, 0));
    let mut c = Case::usage(LOW);
    c.request.previous[0] ^= 1;
    c.run(deny(Reject::Binding), 0, (0, 0));
    let mut c = Case::usage(LOW);
    c.evidence.history.reservations.clear();
    assert_eq!(c.execute(deny(Reject::Policy), 0, (0, 0)), [rejected(Reject::Policy); 2]);

    // Both histories are independently valid, but the new final rewrites usage.
    let mut c = Case::settle(LOW);
    let high = report_image(HIGH, true);
    c.request = SaveRequest::new(&c.evidence.a.0, &high);
    c.evidence.b = Witness(high);
    c.run(deny(Reject::Order), 0, (0, 0));
    for bad in [export(&reserved(MAX)), report_image(LOW, true)] {
        let mut c = Case::usage(LOW);
        c.request = SaveRequest::new(&c.evidence.a.0, &bad);
        c.run(deny(Reject::Order), 0, (0, 0));
    }
    let mut c = Case::usage(LOW);
    let mut reused = report_image(LOW, false);
    reused.rows[1].ticket.sequence = 1;
    c.request = SaveRequest::new(&c.evidence.a.0, &reused);
    c.run(deny(Reject::Order), 0, (0, 0));
}

#[test]
fn u03_u04_u05_exclusive_create_partial_write_and_unpublished_sync() {
    let c = Case::usage(LOW);
    for (route, last) in [
        (Route::RejectBefore(S2, Fault::Io(io::ErrorKind::AlreadyExists, Some(17))), S1),
        (Route::Kill(S2), S2),
        (Route::Inject(Injection::Write), PREFIX),
        (Route::Kill(PREFIX), PREFIX),
        (Route::Inject(Injection::Misread), PREFIX),
        (Route::Inject(Injection::FileSync), S3),
        (Route::Kill(S4), S4),
    ] {
        check(c.run(route, last, (0, 0)), None, None, 579, false);
    }
}

#[test]
fn u06_u07_u08_lost_notice_is_not_a_rename_result() {
    let c = Case::usage(LOW);
    check(c.run(Route::Inject(Injection::BeforeRename), S4, (0, 0)), None, None, 579, false);
    for route in [Route::Inject(Injection::AfterRename), Route::Kill(S5),
                  Route::Inject(Injection::DirSync), Route::Inject(Injection::LostSync)] {
        check(c.run(route, S5, (0, 0)), Some(145), None, 579, false);
    }
}

#[test]
fn u12_c07_ack_replay_does_not_change_identity_history_or_traffic() {
    let c = Case::usage(LOW);
    // Replay the independent accounting history before the storage protocol.
    let mut m = reported(MAX);
    let snapshot = m.snapshot();
    for row in &c.evidence.b.0.rows {
        assert_eq!(m.write(row.ticket, None), Ok(*row));
        assert_eq!(m.snapshot(), snapshot);
    }
    assert!(encode(&export(&m)).unwrap() == c.request.target);
    let v = c.run(Route::MutateDelivery, S7, (1, 1));
    let h = v.header;
    assert_eq!((h.writer, h.epoch, h.last_id, h.last_ticket, h.revision), (OWNER, 1, 8, 2, 2));
    let r = v.original;
    assert_eq!((r.request, r.day, r.month, r.window, r.sequence), (R, 0, 1, 0, 1));
    assert_eq!(v, c.run(Route::Complete, S7, (1, 1)));
}

fn specimen(bytes: Option<&[u8]>, e: &Evidence) -> [Finding; 2] {
    let mut area = Area::new();
    if let Some(file) = bytes { area.seed(LIVE, file); }
    let next = encode(&e.b.0).unwrap();
    area.seed(NEXT_FILE, &next);
    let results = reopen(&mut area, e);
    area.matches(LIVE, bytes, false);
    area.matches(NEXT_FILE, Some(&next), true);
    area.cleanup().unwrap();
    results
}

#[test]
fn u13_missing_damaged_or_linked_never_promotes_preparation() {
    let c = Case::usage(LOW);
    let e = &c.evidence;
    assert_eq!(specimen(None, e), [rejected(Reject::Io); 2]);
    let mut schema = c.live.clone();
    schema[4] += 1;
    let mut extra = c.live.clone();
    extra.push(0);
    for (bytes, why) in [
        (c.live[..c.live.len() - 1].to_vec(), Reject::Truncated),
        (vec![0; FILE_LIMIT + 1], Reject::Size),
        (schema, Reject::Format),
        (extra, Reject::Format),
    ] {
        assert_eq!(specimen(Some(&bytes), e), [rejected(why); 2]);
    }
    let mut area = Area::new();
    area.seed(NEXT_FILE, &c.request.target);
    area.linked();
    assert_eq!(reopen(&mut area, e), [rejected(Reject::Io); 2]);
    area.matches(NEXT_FILE, Some(&c.request.target), true);
    area.cleanup().unwrap();
}

#[test]
fn c02_unpublished_exposure_vs_reopened_overrun() {
    let c = Case::usage(HIGH);
    let original = interrupted(true);
    assert!(encode(&export(&original)).unwrap() == c.request.target);
    assert_eq!(original.held(1), Some(600));
    check(c.run(Route::Kill(S4), S4, (0, 0)), None, None, 579, false);
    assert_eq!(original.held(1), Some(600));
    let b = c.run(Route::Kill(S6), S6, (0, 0));
    check(b, Some(600), None, 600, true);
    assert_eq!(b.effective - b.original.amount, 21);
}

#[test]
fn c03_c07_final_once_even_if_delivery_is_lost() {
    let c = Case::settle(LOW);
    check(c.run(Route::Kill(S4), S4, (0, 0)), Some(145), None, 579, false);
    let before = c.run(Route::Kill(S7), S7, (1, 0));
    let after = c.run(Route::KillAfterSeen, S7, (1, 1));
    assert_eq!(before, after);
    check(after, Some(145), Some(150), 579, false);
    assert_eq!((after.hold - after.effective, after.header.revision), (429, 3));
    assert_eq!((after.header.last_id, after.header.last_ticket, after.adjustments), (8, 3, 1));
}

#[test]
fn c04_cost_or_token_cap_survives_final_and_next_scope() {
    let token = Usage { input: 129, output: 0, total_tokens: 129, ..HIGH };
    for (u, estimate, floor) in [(HIGH, 600, 600), (token, 129, 579)] {
        let c = Case::settle(u);
        check(c.run(Route::Complete, S7, (1, 1)), Some(estimate), Some(150), floor, true);
        // A legitimate future reservation cannot be spliced after a settled cap violation.
        let mut next = adjusted(MAX);
        next.book.clock.sample = sample(31 * DAY, 10);
        let q = Request { scope: 2, ..NEXT };
        let ticket = next.submit_reservation(q).unwrap();
        publish(&mut next, ticket);
        let mut image = export(&next);
        image.rows[..3].copy_from_slice(&report_image(u, true).rows);
        let mut e = c.evidence;
        e.history.reservations.push((q, sample(31 * DAY, 10)));
        assert_eq!(specimen(Some(&encode(&image).unwrap()), &e), [rejected(Reject::Order); 2]);
    }
}

fn zero_image() -> Image {
    let mut m = reported(MAX);
    let proof = evidence(&mut m, 3, 0);
    let t = m.submit_adjustment(proof).unwrap();
    publish(&mut m, t);
    export(&m)
}

#[test]
fn c05_balanced_zero_needs_its_own_proof_and_witness() {
    let mut c = Case::settle(LOW);
    let mut fake = report_image(LOW, true);
    let row = &mut fake.rows[2];
    let Action::Final(ref mut proof) = row.ticket.action else { unreachable!() };
    proof.billed = 0;
    row.after = 0;
    fake.totals.days[0].1 = 0;
    fake.totals.months[0].1 = 0;
    c.request = SaveRequest::new(&c.evidence.a.0, &fake);
    let deny = || Route::RejectBefore(S1, Fault::Invalid(Reject::Adjustment));
    check(c.run(deny(), 0, (0, 0)), Some(145), None, 579, false);
    assert_eq!(specimen(Some(&c.request.target), &c.evidence), [rejected(Reject::Adjustment); 2]);

    let zero = Proof { billed: 0, ..AUTHORIZED };
    let mut c = Case::pair(|| (report_image(LOW, false), zero_image()), vec![zero]);
    assert!(c.request.target == encode(&fake).unwrap());
    check(c.run(Route::Complete, S7, (1, 1)), Some(145), Some(0), 579, false);
    for bad in [vec![], vec![zero, zero], vec![Proof { operation: 4, ..zero }]] {
        c.evidence.proofs = bad;
        c.run(deny(), 0, (0, 0));
        assert_eq!(specimen(Some(&c.request.target), &c.evidence), [rejected(Reject::Adjustment); 2]);
    }
}

#[test]
fn c06_latest_witness_does_not_fall_back_to_an_older_match() {
    let c = Case::usage(LOW);
    let mut e = c.evidence;
    let [a, latest] = specimen(Some(&c.live), &e);
    assert_eq!(latest, rejected(Reject::Continuity));
    check(a.unwrap(), None, None, 579, false);
    // Both issuer histories must themselves fit the eight-ID wire limit.
    let earlier = || {
        let mut b = book(MAX);
        for id in 1..=7 { assert_eq!(b.issue(), Ok(id)); }
        let mut m = Lifecycle::new(b);
        let ticket = m.submit_reservation(R).unwrap();
        publish(&mut m, ticket);
        export(&m)
    };
    e.a = Witness(earlier());
    e.b = Witness(export(&reserved(MAX)));
    let [short, latest] = specimen(Some(&encode(&earlier()).unwrap()), &e);
    assert_eq!(short.unwrap().header.last_id, 7);
    assert_eq!(short.unwrap().header.revision, e.b.0.header.revision);
    assert_eq!(e.b.0.header.last_id, 8);
    assert_eq!(latest, rejected(Reject::Continuity));
    e.a = Witness(export(&reserved(MAX)));
    assert_eq!(specimen(Some(&c.live), &e), [a, a]); // joint rollback still locked
    let broken = || {
        let mut file = export(&reserved(MAX));
        file.totals.days[0].1 = 578;
        file
    };
    e.b = Witness(broken());
    assert_eq!(specimen(Some(&encode(&broken()).unwrap()), &e), [rejected(Reject::Accounting); 2]);
}
