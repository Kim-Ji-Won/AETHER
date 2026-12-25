//! #86. Cooperative lock on a stable sibling, never on the replaced ledger.
//! All storage and all participants are private to this test binary.
use super::*;
use std::fs::TryLockError;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;

mod process;
use self::process::{Address, Group, P, Q, READER};

const LOCK: &str = "fixture.lock";
const ALIAS: &str = "fixture.alias";
const FULL: Activity = Activity {
    entered: 1, created: 1, writes: 2, synced: 1, renamed: 1, dir_synced: 1, emitted: 1,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At { Object, Open, Acquire, Release }

#[derive(Debug, PartialEq, Eq)]
struct Problem(At, Fault);

impl Problem {
    fn description(&self) -> String {
        let label = if matches!(self.1, Fault::Io(io::ErrorKind::Unsupported, _)) {
            "BLOCKED"
        } else { "Error" };
        // Prefix the OS number so the receiver can reconstruct and verify
        // the complete label without echoing untrusted bytes.
        let raw = match self.1 { Fault::Io(_, Some(n)) => n, _ => 0 };
        format!("{raw} {label} {:?} {:?}", self.0, self.1)
    }
}

// Unexpected lock failures must not collapse into Busy or a framing error.
// Recognize only a round-tripped, locally constructed diagnostic.
fn diagnostic(bytes: &[u8]) -> Fault {
    let mut b = bytes;
    if Id::get(&mut b).is_err() || Activity::get(&mut b).is_err() { return Fault::Protocol; }
    let Some(code) = std::str::from_utf8(b).ok()
        .and_then(|s| s.split_once(' ')).and_then(|(n, _)| n.parse::<i32>().ok())
        else { return Fault::Protocol };
    for at in [At::Object, At::Open, At::Acquire, At::Release] {
        for fault in [Fault::from(io::Error::from_raw_os_error(code)),
            Fault::Io(io::ErrorKind::Unsupported, None), Fault::Protocol, Fault::Injected] {
            let problem = Problem(at, fault);
            let label = problem.description();
            if b == label.as_bytes() {
                eprintln!("G586 {label}");
                return problem.1;
            }
        }
    }
    Fault::Protocol
}

// An OS error retains its call site, kind and raw errno. Only the distinct
// try_lock variant permits the normal Busy path.
fn acquired(result: Result<(), TryLockError>) -> Result<bool, Problem> {
    match result {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(Problem(At::Acquire, e.into())),
    }
}

fn identity(path: &Path, handle: Option<&File>, expected: Id) -> TestResult<()> {
    let m = fs::symlink_metadata(path)?;
    ensure(m.len() == 0 && checked(m, false)? == expected)?;
    if let Some(f) = handle {
        ensure(f.metadata()?.len() == 0 && regular(f)? == expected)?;
    }
    Ok(())
}

struct Held(File);

impl Held {
    fn acquire(expected: Id, op: u8) -> Result<Option<Self>, Problem> {
        let path = Path::new(LOCK);
        let verify = |file| identity(path, file, expected).map_err(|e| Problem(At::Object, e));
        verify(None)?;
        if op == Attempt::InjectOpen as u8 { return Err(Problem(At::Open, Fault::Injected)); }
        let f = OpenOptions::new().read(true).write(true)
            .custom_flags(NOFOLLOW | NONBLOCK).open(path).map_err(|e| Problem(At::Open, e.into()))?;
        verify(Some(&f))?;
        let result = if op == Attempt::InjectUnsupported as u8 {
            Err(TryLockError::Error(io::ErrorKind::Unsupported.into()))
        } else { f.try_lock() };
        if !acquired(result)? { return Ok(None); }
        verify(Some(&f))?;
        Ok(Some(Self(f)))
    }

    // Consumes the only writable generation, even if unlock fails. The descriptor
    // can remain open to prove that L04 did not depend on close or exit.
    fn retire(self, expected: Id, inject: bool) -> Result<File, Problem> {
        identity(Path::new(LOCK), Some(&self.0), expected).map_err(|e| Problem(At::Object, e))?;
        if inject { return Err(Problem(At::Release, Fault::Injected)); }
        self.0.unlock().map_err(|e| Problem(At::Release, e.into()))?;
        Ok(self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Attempt {
    Once, Series, InjectOpen, InjectUnsupported, BadSequence, BadLength, BadStage, Eof, Abnormal, Silent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Work { Inspect, Save }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Release { Unlock, ExitHeld, KeepOpen, InjectError }

fn command(code: u8, run: u64) -> Vec<u8> {
    let mut b = vec![code];
    run.put(&mut b);
    b
}

fn opcode(pipe: &mut Channel, tag: Tag, run: u64) -> TestResult<u8> {
    let bytes = pipe.receive(tag)?;
    let mut b = bytes.as_slice();
    let op = u8::get(&mut b)?;
    ensure(u64::get(&mut b)? == run && b.is_empty())?;
    Ok(op)
}

// Bounded diagnostics contain no paths or raw frames.
fn report(label: &str, file: Id, counts: Activity) -> Vec<u8> {
    let mut b = Vec::new();
    file.put(&mut b);
    counts.put(&mut b);
    b.extend_from_slice(label.as_bytes());
    b
}

fn malformed(pipe: &mut Channel, op: u8) -> TestResult<()> {
    if op == Attempt::Eof as u8 { std::process::exit(0); }
    if op == Attempt::Abnormal as u8 { std::process::exit(77); }
    if op == Attempt::Silent as u8 {
        // Withhold the result at a protocol barrier. Neither side can proceed.
        pipe.next();
        pipe.receive(Tag::Work)?;
    } else if op == Attempt::BadStage as u8 {
        pipe.send(Tag::Reached, &[0xff])?;
    } else {
        // No payload follows. A receiver waiting for it will hit its deadline.
        ensure(op == Attempt::BadLength as u8 || op == Attempt::BadSequence as u8)?;
        pipe.invalid_result_header(op == Attempt::BadLength as u8)?;
    }
    pipe.receive(Tag::Work)?;
    Err(Fault::Protocol)
}

fn contend(pipe: &mut Channel, parent: File, run: u64, lock: Id) -> TestResult<()> {
    let (e, request, fault) = submission(pipe, run)?;
    ensure(matches!(fault, Injection::None | Injection::DirSync))?;
    let mut pending = Some(request);
    let bytes = pipe.receive(Tag::Current)?;
    let current = Witness(decode(&bytes, &mut BudgetLeft(HEAP_LIMIT))?);
    ensure(encode(&current.0)? == bytes)?;
    let mut counts = Activity::default();
    let mut n = 0;
    let held = loop {
        pipe.next();
        let ask = pipe.receive(Tag::Try)?;
        n += 1;
        ensure(ask.len() == 2 && ask[0] == n && n <= 5)?;
        let op = ask[1];
        if op >= Attempt::BadSequence as u8 { return malformed(pipe, op); }
        let series = op == Attempt::Series as u8;
        ensure(n == 1 || series)?;
        match Held::acquire(lock, op) {
            Err(why) => {
                pipe.send(Tag::Result, &report(&why.description(), ZERO, counts))?;
                return pipe.send(Tag::End, &[]);
            }
            Ok(None) => {
                pending = None; // never reuse a request after losing contention
                pipe.send(Tag::Result, &report("Busy", lock, counts))?;
                if !series || n == 5 {
                    ensure(pipe.receive(Tag::Continue)? == [0])?;
                    return pipe.send(Tag::End, &[]);
                }
            }
            Ok(Some(held)) => {
                pipe.send(Tag::Result, &report("Held", lock, counts))?;
                break held;
            }
        }
    };

    pipe.next();
    let op = opcode(pipe, Tag::Work, run)?;
    // This is deliberately AFTER acquisition, using an independent Current.
    // The historical request can be internally valid but no longer applicable.
    let now = verify_file(LIVE, &bytes, &e, &current, false)?;
    let audit = inspect_live(&e, &current)?;
    ensure(audit.header == current.0.header)?;
    if op == Work::Save as u8 {
        let request = pending.take().ok_or(Fault::Protocol)?;
        request.validate(&e)?;
        if request.previous != bytes || request.key.prior != audit.header.revision {
            pipe.send(Tag::Decision, &report("Stale", now, counts))?;
        } else {
            pipe.send(Tag::Decision, &report("Current", now, counts))?;
            match replace(pipe, parent, request, e, fault, &mut counts) {
                Ok(()) => ensure(counts == FULL)?,
                Err(Fault::Injected) if fault == Injection::DirSync =>
                    pipe.send(Tag::Decision, &report("InjectedDirSync", now, counts))?,
                Err(err) => return Err(err),
            }
        }
    } else {
        ensure(op == Work::Inspect as u8)?;
        pipe.send(Tag::Decision, &report("Reviewed", now, counts))?;
    }

    pipe.next();
    let end = opcode(pipe, Tag::Release, run)?;
    if end == Release::ExitHeld as u8 {
        ensure(counts == FULL)?;
        identity(Path::new(LOCK), Some(&held.0), lock)?;
        pipe.send(Tag::Released, &report("ExitingHeld", lock, counts))?;
        pipe.send(Tag::End, &[])?;
        // exit does not unwind this stack. In particular Held cannot be
        // dropped by a normal return through the libtest wrapper.
        std::hint::black_box(&held);
        std::process::exit(0);
    }
    let keep = end == Release::KeepOpen as u8;
    let inject = end == Release::InjectError as u8;
    ensure(keep || inject || end == Release::Unlock as u8)?;
    match held.retire(lock, inject) {
        Err(e) => pipe.send(Tag::Released, &report(&e.description(), lock, counts))?,
        Ok(retired) => {
            pipe.send(Tag::Released, &report("Unlocked", lock, counts))?;
            if keep {
                pipe.next();
                // A correctly framed old command is a domain rejection. No path
                // from this state can get back to replace or reacquire a lock.
                ensure(opcode(pipe, Tag::Work, run)? == Work::Save as u8)?;
                identity(Path::new(LOCK), Some(&retired), lock)?;
                pipe.send(Tag::Decision, &report("Retired", lock, counts))?;
            }
            drop(retired);
        }
    }
    pipe.send(Tag::End, &[])
}

// Only the supervisor owns paths. Track the exact objects created by setup
// or identified at S2. A name alone never grants permission to delete.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Spec { Valid, Missing, Symlink, Directory, Mode, HardLink, Nonempty, WrongId }

struct Lab {
    root: PathBuf,
    addr: Address,
    spec: Spec,
    owned: Vec<(&'static str, Id)>,
    live: Id,
    next: Option<Id>,
    group: Group,
    cleaned: bool,
}

impl Lab {
    fn address() -> Address {
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let case = (u64::from(std::process::id()) << 24) | serial;
        assert!(serial < 1 << 24);
        Address { case, dir: ZERO, lock: ZERO }
    }

    fn seed(mut addr: Address, a: &[u8], spec: Spec) -> Self {
        let root = std::env::temp_dir().join(addr.name());
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        addr.dir = checked(fs::symlink_metadata(&root).unwrap(), true).unwrap();
        let mut original = create(&root.join(LIVE)).unwrap();
        original.write_all(a).unwrap();
        let live = regular(&original).unwrap();
        drop(original);
        let mut owned = vec![];
        let path = root.join(LOCK);
        match spec {
            Spec::Missing => (),
            Spec::Symlink => symlink(LIVE, &path).unwrap(),
            Spec::Directory => fs::DirBuilder::new().mode(0o700).create(&path).unwrap(),
            _ => {
                let mut file = create(&path).unwrap();
                let key = regular(&file).unwrap();
                assert_eq!(key.0, addr.dir.0);
                identity(&path, Some(&file), key).unwrap();
                match spec {
                    Spec::Mode => file.set_permissions(fs::Permissions::from_mode(0o400)).unwrap(),
                    Spec::HardLink => {
                        fs::hard_link(&path, root.join(ALIAS)).unwrap();
                        owned.push((ALIAS, key));
                    }
                    Spec::Nonempty => file.write_all(&[1]).unwrap(),
                    _ => (),
                }
                drop(file);
            }
        }
        if spec != Spec::Missing {
            let actual = id(&fs::symlink_metadata(&path).unwrap());
            owned.push((LOCK, actual));
            addr.lock = if spec == Spec::WrongId { live } else { actual };
        }
        let lab = Self { root, addr, spec, owned, live, next: None, group: Group::new(), cleaned: false };
        lab.check_paths().unwrap();
        lab
    }

    fn check_paths(&self) -> TestResult<()> {
        ensure(checked(fs::symlink_metadata(&self.root)?, true)? == self.addr.dir)?;
        for (name, expected) in &self.owned {
            ensure(id(&fs::symlink_metadata(self.root.join(name))?) == *expected)?;
        }
        let p = self.root.join(LOCK);
        if self.spec == Spec::Missing {
            return ensure(matches!(fs::symlink_metadata(p), Err(e) if e.kind() == io::ErrorKind::NotFound));
        }
        let m = fs::symlink_metadata(&p)?;
        match self.spec {
            Spec::Symlink => ensure(m.is_symlink() && fs::read_link(p)? == Path::new(LIVE)),
            Spec::Directory => ensure(m.is_dir()),
            Spec::Mode => ensure(m.mode() & 0o7777 == 0o400 && m.len() == 0),
            Spec::HardLink => ensure(m.nlink() == 2 && m.len() == 0),
            Spec::Nonempty => {
                let mut data = [0; 1];
                open(&p)?.read_exact(&mut data)?;
                ensure(m.len() == 1 && data == [1])
            }
            Spec::WrongId => ensure(regular(&open(&p)?)? != self.addr.lock && m.len() == 0),
            Spec::Valid => identity(&p, None, self.addr.lock),
            Spec::Missing => unreachable!(),
        }
    }

    fn contents(&self, published: &[u8], residue: Option<&[u8]>) -> TestResult<()> {
        self.check_paths()?;
        for (name, expected, key) in [(LIVE, Some(published), Some(self.live)),
                                         (NEXT_FILE, residue, self.next)] {
            let path = self.root.join(name);
            if let Some(bytes) = expected {
                let file = open(&path)?;
                ensure(Some(regular(&file)?) == key)?;
                let mut buf = [0; FILE_LIMIT + 1];
                ensure(read_bounded(file, &mut buf)? == bytes)?;
            } else {
                ensure(key.is_none() && matches!(fs::symlink_metadata(path),
                    Err(e) if e.kind() == io::ErrorKind::NotFound))?;
            }
        }
        Ok(())
    }

    fn record(&mut self, stage: u8, key: Id) -> TestResult<()> {
        self.check_paths()?;
        if stage == S2 {
            ensure(self.next.is_none() && key != ZERO && key != self.live && key != self.addr.lock)?;
            ensure(regular(&open(&self.root.join(NEXT_FILE))?)? == key)?;
            self.next = Some(key);
        } else {
            ensure(key == ZERO)?;
            if stage == S5 {
                let new = self.next.ok_or(Fault::Protocol)?;
                ensure(regular(&open(&self.root.join(LIVE))?)? == new)?;
                self.live = new;
                self.next = None;
            }
        }
        Ok(())
    }

    fn allowed(&self, confirmed: bool) -> TestResult<()> {
        ensure(confirmed && self.group.idle() && !self.cleaned)
    }

    fn review(&mut self, e: &Evidence, confirmed: bool) -> TestResult<[Finding; 2]> {
        self.allowed(confirmed)?;
        let group = &mut self.group;
        group.start(READER, &self.root, self.addr, false)?;
        e.transmit(|tag, bytes| {
            let replies: &[Tag] = if tag == Tag::Second { &[Tag::Review, Tag::Review, Tag::End] } else { &[] };
            group.send(READER, tag, bytes, replies)
        })?;
        let a = finding(&group.recv(READER, Tag::Review)?)?;
        let b = finding(&group.recv(READER, Tag::Review)?)?;
        group.finish(READER)?;
        Ok([a, b])
    }

    fn cleanup(&mut self, confirmed: bool) -> TestResult<()> {
        self.allowed(confirmed)?;
        self.check_paths()?;
        let mut files = self.owned.clone();
        files.push((LIVE, self.live));
        if let Some(key) = self.next { files.push((NEXT_FILE, key)); }
        ensure(fs::read_dir(&self.root)?.count() == files.len())?;
        for (name, key) in files {
            let p = self.root.join(name);
            let m = fs::symlink_metadata(&p)?;
            ensure(id(&m) == key)?;
            if m.is_dir() { fs::remove_dir(p)?; } else { fs::remove_file(p)?; }
        }
        fs::remove_dir(&self.root)?;
        self.cleaned = true;
        Ok(())
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        if !self.cleaned && (self.group.stop().is_err() || self.cleanup(true).is_err()) {
            eprintln!("G586 retained area: reap or identity unconfirmed");
        }
    }
}

struct Plan {
    writers: [Case; 2],
    // Frozen independently before seeding. No observed cut or winner is in here.
    witnesses: Case,
    current: [Vec<u8>; 2],
}

impl Plan {
    fn usage(usage: Usage) -> Self {
        let witnesses = Case::usage(usage);
        let current = [witnesses.live.clone(), witnesses.request.target.clone()];
        Self { writers: [Case::usage(usage), Case::usage(usage)], witnesses, current }
    }
}

// Save slots and relay frames are owned by this scope, never by the reader.
struct Round<'a> {
    lab: &'a mut Lab,
    slots: [Slot; 2],
    relay: [Option<SaveAck>; 2],
    step: [usize; 2],
    attempts: [u8; 2],
    actions: [Activity; 2],
}

impl Round<'_> {
    fn setup(&mut self, plan: &Plan, fault: Injection) -> TestResult<()> {
        for who in [P, Q] {
            let c = &plan.writers[who];
            let req = &c.request;
            let slot = &mut self.slots[who];
            ensure(slot.submit(req)? && !slot.submit(req)?)?;
            let group = &mut self.lab.group;
            group.start(who, &self.lab.root, self.lab.addr, false)?;
            c.evidence.transmit(|tag, b| group.send(who, tag, b, &[]))?;
            let mut b = vec![if who == P { fault as u8 } else { Injection::None as u8 }];
            req.key.put(&mut b);
            for (tag, data) in [(Tag::Request, &b), (Tag::Previous, &req.previous),
                (Tag::Target, &req.target), (Tag::Current, &plan.current[who])] {
                group.send(who, tag, data, &[])?;
            }
            group.flush(who)?;
        }
        Ok(())
    }

    fn expect(&mut self, who: usize, tag: Tag, label: &str, key: Id) -> TestResult<()> {
        let bytes = self.lab.group.recv(who, tag)?;
        if bytes != report(label, key, self.actions[who]) { return Err(diagnostic(&bytes)); }
        self.lab.check_paths()?;
        self.lab.group.advance(who)
    }

    fn ask(&mut self, who: usize, op: Attempt) -> TestResult<()> {
        self.attempts[who] += 1;
        let n = self.attempts[who];
        ensure(n == 1 || (op == Attempt::Series && n <= 5))?;
        self.lab.group.send(who, Tag::Try, &[n, op as u8], &[Tag::Result])
    }

    fn outcome(&mut self, who: usize) -> TestResult<bool> {
        let bytes = self.lab.group.recv(who, Tag::Result)?;
        let empty = Activity::default();
        let held = bytes == report("Held", self.lab.addr.lock, empty);
        if !held && bytes != report("Busy", self.lab.addr.lock, empty) {
            return Err(diagnostic(&bytes));
        }
        println!("G586 lane={who} attempt={} held={held}", self.attempts[who]);
        self.lab.check_paths()?;
        self.lab.group.advance(who)?;
        Ok(held)
    }

    fn acquire(&mut self, who: usize) -> TestResult<()> {
        self.ask(who, Attempt::Once)?;
        ensure(self.outcome(who)?)
    }

    fn loser(&mut self, who: usize) -> TestResult<()> {
        ensure(self.step[who] == 0 && self.actions[who] == Activity::default())?;
        self.slots[who].lose();
        self.lab.group.send(who, Tag::Continue, &[0], &[Tag::End])?;
        self.lab.group.finish(who)?;
        self.lab.check_paths()
    }

    fn work(&mut self, who: usize, work: Work, label: &str) -> TestResult<()> {
        let replies: &[Tag] = if label == "Current" { &[Tag::Decision, Tag::Reached] }
            else { &[Tag::Decision] };
        let run = self.lab.addr.epoch(who);
        self.lab.group.send(who, Tag::Work, &command(work as u8, run), replies)?;
        self.expect(who, Tag::Decision, label, self.lab.live)
    }

    // Mirror only verified progress. If the writer is killed, there is no
    // inference about any stage past its last full Reached frame.
    fn reach(&mut self, who: usize, through: u8) -> TestResult<()> {
        let stop = STEPS.iter().position(|&s| s == through).ok_or(Fault::Protocol)?;
        ensure(self.step[who] <= stop)?;
        while self.step[who] <= stop {
            let index = self.step[who];
            let stage = STEPS[index];
            if index == 0 {
                self.work(who, Work::Save, "Current")?;
            } else {
                let tags: &[Tag] = if stage == S7 { &[Tag::Ack, Tag::Reached] } else { &[Tag::Reached] };
                // Start the supervisor clock before the child receives permission.
                // A slow return from the child cannot extend this stage.
                self.lab.group.advance(who)?;
                self.lab.group.send(who, Tag::Continue, &[STEPS[index - 1]], tags)?;
            }
            if stage == S7 {
                let ack = SaveAck::parse(&self.lab.group.recv(who, Tag::Ack)?)?;
                let owner = &mut self.slots[who];
                ensure(ack.matches(&owner.save.as_ref().unwrap().0) && self.relay[who].is_none())?;
                self.relay[who] = Some(ack);
                owner.transition(Phase::Barriers, Phase::Emitted);
            }
            let reached = self.lab.group.recv(who, Tag::Reached)?;
            let mut b = reached.as_slice();
            ensure(u8::get(&mut b)? == stage)?;
            let file = Id::get(&mut b)?;
            ensure(b.is_empty())?;
            self.lab.record(stage, file)?;
            let count = &mut self.actions[who];
            match stage {
                S1 => count.entered += 1,
                S2 => count.created += 1,
                PREFIX | S3 => count.writes += 1,
                S4 => count.synced += 1,
                S5 => count.renamed += 1,
                S6 => {
                    count.dir_synced += 1;
                    self.slots[who].transition(Phase::Pending, Phase::Barriers);
                }
                S7 => count.emitted += 1,
                _ => return Err(Fault::Protocol),
            }
            self.step[who] += 1;
        }
        Ok(())
    }

    fn end(&mut self, who: usize, mode: Release) -> TestResult<()> {
        if self.step[who] == STEPS.len() {
            ensure(self.actions[who] == FULL && self.slots[who].observations == 0)?;
            self.lab.group.send(who, Tag::Continue, &[S7], &[])?;
        }
        let run = self.lab.addr.epoch(who);
        let replies: &[Tag] = if mode == Release::KeepOpen { &[Tag::Released] }
            else { &[Tag::Released, Tag::End] };
        self.lab.group.send(who, Tag::Release, &command(mode as u8, run), replies)?;
        let expected = match mode {
            Release::ExitHeld => "ExitingHeld".to_string(),
            Release::InjectError => Problem(At::Release, Fault::Injected).description(),
            _ => "Unlocked".to_string(),
        };
        self.expect(who, Tag::Released, &expected, self.lab.addr.lock)?;
        if mode != Release::KeepOpen { self.lab.group.finish(who)?; }
        Ok(())
    }

    fn observe(&mut self, who: usize) -> TestResult<()> {
        let ack = self.relay[who].as_ref().ok_or(Fault::Protocol)?;
        let owner = &mut self.slots[who];
        ensure(owner.phase() == Phase::Emitted && owner.observations == 0)?;
        ensure(owner.observe(ack) && !owner.observe(ack) && owner.observations == 1)
    }

    fn save(&mut self, who: usize, mode: Release) -> TestResult<()> {
        self.reach(who, S7)?;
        self.end(who, mode)?;
        self.observe(who)
    }

    fn handoff(&mut self) -> TestResult<()> {
        self.acquire(Q)?;
        self.work(Q, Work::Inspect, "Reviewed")?;
        self.end(Q, Release::Unlock)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum View { Before, Prepared, Published }

fn run(mut plan: Plan, spec: Spec, fault: Injection, view: View, expected: impl Into<Option<[(u8, u8); 2]>>,
       exchange: impl FnOnce(&mut Round) -> TestResult<()>) -> Audit {
    let start = std::time::Instant::now();
    let addr = Lab::address();
    for who in [P, Q] { plan.writers[who].request.bind(addr.epoch(who)); }
    let mut lab = Lab::seed(addr, &plan.writers[P].live, spec);
    lab.contents(&plan.writers[P].live, None).unwrap();
    {
        let mut r = Round { lab: &mut lab, slots: [Slot::default(), Slot::default()],
            relay: [None, None], step: [0; 2], attempts: [0; 2], actions: [Activity::default(); 2] };
        r.setup(&plan, fault).unwrap();
        exchange(&mut r).unwrap();
        assert!(r.lab.group.idle());
        let counts = std::array::from_fn(|i| (r.actions[i].emitted, r.slots[i].observations));
        if let Some(exact) = expected.into() {
            assert_eq!(counts, exact);
        } else {
            assert!(counts == P_ACK || counts == [(0, 0), (1, 1)]);
        }
        for who in [P, Q] {
            let slot = &mut r.slots[who];
            assert_eq!(r.actions[who].emitted, u8::from(r.relay[who].is_some()));
            if slot.phase() != Phase::Seen { slot.lose(); }
            assert!(!slot.submit(&plan.writers[who].request).unwrap());
            assert!(r.lab.group.status(who).is_some());
        }
        println!("G586 writers reaped steps={:?} attempts={:?} actions={:?} ACK={counts:?}",
            r.step, r.attempts, r.actions);
    }

    let case = plan.witnesses;
    let live = if view == View::Published { &case.request.target } else { &case.live };
    let residue = (view == View::Prepared).then_some(case.request.target.as_slice());
    lab.contents(live, residue).unwrap();
    let pair = lab.review(&case.evidence, true).unwrap();
    lab.contents(live, residue).unwrap();
    let which = usize::from(view == View::Published);
    let expected = if which == 0 { &case.evidence.a } else { &case.evidence.b };
    let audit = pair[which].unwrap();
    assert_eq!(pair[1 - which], rejected(Reject::Continuity));
    assert_eq!(audit.header, expected.0.header);
    assert_eq!(audit.original, expected.0.rows[0].original);
    assert_eq!((audit.original.amount, audit.header.reservations), (579, 1));
    assert_eq!(audit.outstanding, audit.billed.is_none());
    assert_eq!(audit.adjustments, u8::from(audit.billed.is_some()));
    let loads = lab.group.loads();
    lab.cleanup(true).unwrap();
    assert!(matches!(fs::symlink_metadata(&lab.root), Err(e) if e.kind() == io::ErrorKind::NotFound));
    println!("G586 {spec:?} {view:?} reader reaped, removed, lanes={loads:?} elapsed_ms={}",
        start.elapsed().as_millis());
    audit
}

const ZERO_ACK: [(u8, u8); 2] = [(0, 0); 2];
const P_ACK: [(u8, u8); 2] = [(1, 1), (0, 0)];

fn normal(audit: Audit) {
    check(audit, Some(145), None, 579, false);
    assert_eq!(audit.header.revision, 2);
    assert_eq!(audit.hold - audit.estimate.unwrap(), 434);
}

#[test]
fn l01_both_directions() {
    for winner in [P, Q] {
        let loser = 1 - winner;
        let mut plan = Plan::usage(LOW);
        plan.current[winner] = plan.witnesses.live.clone();
        let mut expected = ZERO_ACK;
        expected[winner] = (1, 1);
        let audit = run(plan, Spec::Valid, Injection::None, View::Published, expected, |r| {
            r.acquire(winner)?;
            r.ask(loser, Attempt::Once)?;
            ensure(!r.outcome(loser)?)?;
            r.loser(loser)?;
            let req = &r.slots[winner].save.as_ref().unwrap().0;
            r.lab.contents(&req.previous, None)?;
            r.save(winner, Release::Unlock)
        });
        normal(audit);
    }
}

#[test]
fn l02_ready_race() {
    let mut plan = Plan::usage(LOW);
    plan.current[Q] = plan.witnesses.live.clone();
    let audit = run(plan, Spec::Valid, Injection::None, View::Published, None, |r| {
        // Both pipes flushed at setup. Enqueue both before processing either result.
        r.ask(P, Attempt::Once)?;
        r.ask(Q, Attempt::Once)?;
        let held = [r.outcome(P)?, r.outcome(Q)?];
        ensure(held[P] != held[Q])?;
        let winner = usize::from(held[Q]);
        r.loser(1 - winner)?;
        r.save(winner, Release::Unlock)
    });
    normal(audit);
}

#[test]
fn l03_stable_lock_across_rename_and_relay() {
    let audit = run(Plan::usage(LOW), Spec::Valid, Injection::None, View::Published, P_ACK, |r| {
        let old = r.lab.live;
        r.acquire(P)?;
        for point in [S4, S5, S6, S7] {
            r.reach(P, point)?;
            let req = &r.slots[P].save.as_ref().unwrap().0;
            if point == S4 {
                ensure(r.lab.live == old && r.lab.next.is_some())?;
                r.lab.contents(&req.previous, Some(&req.target))?;
            } else {
                ensure(r.lab.live != old)?;
                r.lab.contents(&req.target, None)?;
            }
            r.ask(Q, Attempt::Series)?;
            ensure(!r.outcome(Q)?)?;
            r.slots[Q].lose();
            if point == S7 { ensure(r.relay[P].is_some() && r.slots[P].observations == 0)?; }
        }
        r.end(P, Release::Unlock)?;
        r.ask(Q, Attempt::Series)?;
        ensure(r.attempts[Q] == 5 && r.outcome(Q)?)?;
        r.work(Q, Work::Inspect, "Reviewed")?;
        r.end(Q, Release::Unlock)?;
        r.observe(P)
    });
    normal(audit);
}

#[test]
fn l04_retired_writer_cannot_resume() {
    for (usage, cost) in [(LOW, 145u128), (HIGH, 600)] {
        let mut plan = Plan::usage(usage);
        plan.writers[Q] = Case::settle(usage);
        plan.witnesses = Case::settle(usage);
        let audit = run(plan, Spec::Valid, Injection::None, View::Published, [(1, 1); 2], |r| {
            r.acquire(P)?;
            r.save(P, Release::KeepOpen)?;
            r.acquire(Q)?;
            // P is still alive with its original descriptor. This is a valid
            // command for a retired generation, not a malformed frame.
            let run = r.lab.addr.epoch(P);
            r.lab.group.send(P, Tag::Work, &command(Work::Save as u8, run), &[Tag::Decision, Tag::End])?;
            r.expect(P, Tag::Decision, "Retired", r.lab.addr.lock)?;
            r.lab.group.finish(P)?;
            r.lab.contents(&r.slots[Q].save.as_ref().unwrap().0.previous, None)?;
            r.save(Q, Release::Unlock)
        });
        check(audit, Some(cost), Some(150), cost.max(579), cost == 600);
        assert_eq!((audit.header.revision, audit.adjustments, audit.outstanding), (3, 1, false));
    }
}

#[test]
fn l05_exit_with_live_descriptor() {
    let audit = run(Plan::usage(LOW), Spec::Valid, Injection::None, View::Published, P_ACK, |r| {
        r.acquire(P)?;
        r.save(P, Release::ExitHeld)?;
        ensure(r.lab.group.status(P).unwrap().code() == Some(0))?;
        r.handoff()
    });
    normal(audit);
}

#[test]
fn l06_l07_kill_before_and_after_rename() {
    for (stage, view) in [(S4, View::Prepared), (S5, View::Published)] {
        let mut plan = Plan::usage(HIGH);
        if stage == S4 { plan.current[Q] = plan.witnesses.live.clone(); }
        let audit = run(plan, Spec::Valid, Injection::None, view, ZERO_ACK, |r| {
            r.acquire(P)?;
            r.reach(P, stage)?;
            r.lab.group.cut(P)?;
            ensure(r.lab.group.status(P).unwrap().signal() == Some(9))?;
            ensure(r.actions[P].dir_synced == 0 && r.actions[P].renamed == u8::from(stage == S5))?;
            r.handoff()
        });
        if stage == S4 {
            check(audit, None, None, 579, false);
            assert_eq!(audit.header.revision, 1);
        } else {
            check(audit, Some(600), None, 600, true);
            assert_eq!(audit.effective - audit.original.amount, 21);
        }
    }
}

#[test]
fn l08_current_review_does_not_rebase_a_stale_save() {
    let mut plan = Plan::usage(LOW);
    plan.writers[Q] = Case::usage(HIGH);
    assert_eq!(plan.writers[P].request.previous, plan.writers[Q].request.previous);
    assert_ne!(plan.writers[P].request.target, plan.writers[Q].request.target);
    let audit = run(plan, Spec::Valid, Injection::None, View::Published, P_ACK, |r| {
        r.acquire(P)?;
        r.save(P, Release::Unlock)?;
        r.acquire(Q)?;
        let before = r.lab.live;
        r.work(Q, Work::Save, "Stale")?;
        r.end(Q, Release::Unlock)?;
        ensure(r.lab.live == before && r.step[Q] == 0)
    });
    normal(audit);
}

#[test]
fn l09_relay_is_independent_of_unlock() {
    let audit = run(Plan::usage(LOW), Spec::Valid, Injection::None, View::Published, P_ACK, |r| {
        r.acquire(P)?;
        r.reach(P, S7)?;
        r.end(P, Release::Unlock)?;
        r.acquire(Q)?;
        let old = r.relay[P].as_ref().unwrap();
        let [first, next] = &mut r.slots;
        let request = first.save.as_ref().unwrap().0.clone();
        challenge(first, &request, old);
        ensure(first.phase() == Phase::Emitted && first.observations == 0)?;
        // Q has a real pending submission. Also model an emitted slot and
        // lost delivery without manufacturing a second physical write.
        let mut replaced = next.clone();
        ensure(!next.observe(old) && next.phase() == Phase::Pending && next.observations == 0)?;
        replaced.transition(Phase::Pending, Phase::Barriers);
        replaced.transition(Phase::Barriers, Phase::Emitted);
        ensure(!replaced.observe(old) && replaced.phase() == Phase::Emitted)?;
        let mut lost = first.clone();
        lost.lose();
        ensure(!lost.observe(old) && lost.phase() == Phase::Unknown && lost.observations == 0)?;
        r.observe(P)?;
        r.work(Q, Work::Inspect, "Reviewed")?;
        r.end(Q, Release::Unlock)
    });
    normal(audit);
}

#[test]
fn l10_bad_objects_never_enter_storage() {
    for spec in [Spec::Missing, Spec::Symlink, Spec::Directory, Spec::Mode,
                 Spec::HardLink, Spec::Nonempty, Spec::WrongId] {
        let audit = run(Plan::usage(LOW), spec, Injection::None, View::Before, ZERO_ACK, |r| {
            let why = if spec == Spec::Missing { Fault::Io(io::ErrorKind::NotFound, Some(2)) }
                else { Fault::Protocol };
            let expected = Problem(At::Object, why).description();
            for who in [P, Q] {
                r.lab.group.send(who, Tag::Try, &[1, Attempt::Once as u8], &[Tag::Result, Tag::End])?;
                r.attempts[who] += 1;
                r.expect(who, Tag::Result, &expected, ZERO)?;
                r.lab.group.finish(who)?;
            }
            Ok(())
        });
        check(audit, None, None, 579, false);
    }
}

#[test]
fn l11_error_classification_and_injected_handoff_failure() {
    // Synthetic return values exercise classification only. Real contention is L01–03.
    for kind in [io::ErrorKind::Unsupported, io::ErrorKind::PermissionDenied,
                 io::ErrorKind::WouldBlock] {
        let err = acquired(Err(TryLockError::Error(io::Error::from(kind)))).unwrap_err();
        assert_eq!(err, Problem(At::Acquire, Fault::Io(kind, None)));
        assert_eq!(err.description().contains("BLOCKED"), kind == io::ErrorKind::Unsupported);
    }
    let raw = Problem(At::Acquire, io::Error::from_raw_os_error(13).into());
    assert_eq!(diagnostic(&report(&raw.description(), ZERO, Activity::default())), raw.1);
    let denied = run(Plan::usage(LOW), Spec::Valid, Injection::None, View::Before, ZERO_ACK, |r| {
        for (who, attempt, problem) in [
            (P, Attempt::InjectOpen, Problem(At::Open, Fault::Injected)),
            (Q, Attempt::InjectUnsupported, Problem(At::Acquire, Fault::Io(io::ErrorKind::Unsupported, None))),
        ] {
            r.attempts[who] += 1;
            r.lab.group.send(who, Tag::Try, &[1, attempt as u8], &[Tag::Result, Tag::End])?;
            r.expect(who, Tag::Result, &problem.description(), ZERO)?;
            r.lab.group.finish(who)?;
        }
        Ok(())
    });
    check(denied, None, None, 579, false);
    let audit = run(Plan::usage(LOW), Spec::Valid, Injection::None, View::Published, [(1, 0), (0, 0)], |r| {
        r.acquire(P)?;
        r.ask(Q, Attempt::Once)?;
        ensure(!r.outcome(Q)?)?;
        r.loser(Q)?;
        r.reach(P, S7)?;
        r.end(P, Release::InjectError)?;
        let owner = &mut r.slots[P];
        owner.lose();
        ensure(!owner.observe(r.relay[P].as_ref().unwrap()) && owner.phase() == Phase::Unknown)
    });
    normal(audit);
}

#[test]
fn l11_injected_dir_sync_keeps_publication_without_ack() {
    let audit = run(Plan::usage(HIGH), Spec::Valid, Injection::DirSync, View::Published, ZERO_ACK, |r| {
        let original = r.lab.live;
        r.acquire(P)?;
        r.reach(P, S5)?;
        r.lab.group.send(P, Tag::Continue, &[S5], &[Tag::Decision])?;
        r.expect(P, Tag::Decision, "InjectedDirSync", original)?;
        r.end(P, Release::Unlock)?;
        r.handoff()
    });
    check(audit, Some(600), None, 600, true);
}

#[test]
fn l12_peer_fault_stops_both_lanes() {
    use Attempt::*;
    for (op, stage) in [(BadSequence, S4), (BadLength, S5), (BadStage, S4),
                        (Eof, S5), (Abnormal, S4), (Silent, S5)] {
        let view = if stage == S4 { View::Prepared } else { View::Published };
        let audit = run(Plan::usage(LOW), Spec::Valid, Injection::None, view, ZERO_ACK, |r| {
            r.acquire(P)?;
            r.reach(P, stage)?;
            let p_deadline = r.lab.group.limit(P);
            r.ask(Q, op)?;
            // P is blocked in Continue. Do not wait on Q synchronously. The
            // supervisor must fail on Q's bad frame/exit or the earliest clock.
            let error = r.lab.group.wait_for_fault();
            ensure(r.lab.group.limit(P) == p_deadline)?;
            r.lab.group.stop()?;
            ensure(r.lab.group.status(P).unwrap().signal() == Some(9))?;
            let q = r.lab.group.status(Q).unwrap();
            match op {
                Silent => ensure(error == Fault::Deadline)?,
                Eof => ensure(error == Fault::Exit && q.code() == Some(0))?,
                Abnormal => ensure(error == Fault::Exit && q.code() == Some(77))?,
                _ => ensure(error == Fault::Protocol && q.signal() == Some(9))?,
            }
            println!("G586 controlled fault {op:?} {error:?} both reaped");
            Ok(())
        });
        if stage == S4 { check(audit, None, None, 579, false); } else { normal(audit); }
    }
}

#[test]
fn l12_wrong_continue_while_other_channel_is_silent() {
    let audit = run(Plan::usage(LOW), Spec::Valid, Injection::None, View::Prepared, ZERO_ACK, |r| {
        r.acquire(P)?;
        r.reach(P, S4)?;
        r.ask(Q, Attempt::Silent)?;
        r.lab.group.flush(Q)?;
        // While Q owes a Result, corrupt only the stage inside P's valid
        // Continue frame. A sequential wait on Q would instead time out.
        r.lab.group.send(P, Tag::Continue, &[S5], &[Tag::Reached])?;
        ensure(r.lab.group.wait_for_fault() == Fault::Exit)?;
        r.lab.group.stop()?;
        ensure(r.lab.group.status(P).unwrap().code() == Some(76))?;
        ensure(r.lab.group.status(Q).unwrap().signal() == Some(9))
    });
    check(audit, None, None, 579, false);
}

#[test]
fn l12_partial_start_and_unconfirmed_reap_guard() {
    let case = Case::usage(LOW);
    let mut lab = Lab::seed(Lab::address(), &case.live, Spec::Valid);
    lab.group.start(P, &lab.root, lab.addr, false).unwrap();
    assert_eq!(lab.group.start(Q, &lab.root, lab.addr, true), Err(Fault::Injected));
    assert!(lab.review(&case.evidence, true).is_err() && lab.cleanup(true).is_err());
    lab.group.stop().unwrap();
    assert!(lab.group.idle() && lab.group.status(P).is_some() && lab.group.status(Q).is_some());
    // Inject only loss of evidence. No real child is left behind.
    assert!(lab.review(&case.evidence, false).is_err() && lab.cleanup(false).is_err());
    assert!(lab.group.status(READER).is_none() && !lab.cleaned);
    lab.contents(&case.live, None).unwrap();
    let [a, b] = lab.review(&case.evidence, true).unwrap();
    check(a.unwrap(), None, None, 579, false);
    assert_eq!(b, rejected(Reject::Continuity));
    lab.contents(&case.live, None).unwrap();
    lab.cleanup(true).unwrap();
}
