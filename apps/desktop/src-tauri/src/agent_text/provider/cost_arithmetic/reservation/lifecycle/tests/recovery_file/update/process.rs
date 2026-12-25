//! A private, bounded pipe dialogue with one exact libtest helper.
//! stdout belongs to libtest. Only framed binary stderr and stdin cross this boundary.
use super::*;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

pub(super) const LIVE: &str = "fixture";
pub(super) const NEXT_FILE: &str = "fixture.next";
pub(super) type Id = (u64, u64);
pub(super) const ZERO: Id = (0, 0);
pub(super) const STEP: Duration = Duration::from_secs(5);
pub(super) const LIFE: Duration = Duration::from_secs(30);
pub(super) const REAP: Duration = Duration::from_secs(5);
pub(super) const HEADER: usize = 8;
pub(super) const CONTROL: usize = 128;
const DATA: usize = 8192;
const LIMIT: usize = 65536;
const COUNT: u8 = 64;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Fault {
    Invalid(Reject),
    Io(io::ErrorKind, Option<i32>),
    Protocol,
    Injected,
    Lost,
    Deadline,
    Exit,
}

pub(super) type TestResult<T> = Result<T, Fault>;

impl From<Reject> for Fault {
    fn from(e: Reject) -> Self { Self::Invalid(e) }
}

impl From<io::Error> for Fault {
    fn from(e: io::Error) -> Self { Self::Io(e.kind(), e.raw_os_error()) }
}

pub(super) fn ensure(ok: bool) -> TestResult<()> {
    if ok { Ok(()) } else { Err(Fault::Protocol) }
}

// macOS SDK sys/fcntl.h. No third-party dependency or general path in the protocol.
pub(super) const NOFOLLOW: i32 = 0x100;
const DIRECTORY: i32 = 0x100000;
pub(super) const NONBLOCK: i32 = 4;

pub(super) fn id(m: &fs::Metadata) -> Id { (m.dev(), m.ino()) }

pub(super) fn checked(m: fs::Metadata, directory: bool) -> TestResult<Id> {
    if directory {
        ensure(m.is_dir() && m.mode() & 0o7777 == 0o700)?;
    } else {
        ensure(m.is_file() && m.nlink() == 1 && m.mode() & 0o7777 == 0o600)?;
    }
    Ok(id(&m))
}

pub(super) fn regular(file: &File) -> TestResult<Id> {
    checked(file.metadata()?, false)
}

pub(super) fn open(path: &Path) -> TestResult<File> {
    let expected = checked(fs::symlink_metadata(path)?, false)?;
    let f = OpenOptions::new().read(true).custom_flags(NOFOLLOW | NONBLOCK).open(path)?;
    ensure(regular(&f)? == expected)?;
    Ok(f)
}

pub(super) fn private_dir(expected: Id) -> TestResult<File> {
    let f = OpenOptions::new().read(true).custom_flags(NOFOLLOW | DIRECTORY).open(".")?;
    ensure(checked(f.metadata()?, true)? == expected)?;
    Ok(f)
}

pub(super) fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(NOFOLLOW).open(path)
}

// The parent, never the writer, owns deletion. A rename transfers the inode, not
// permission to unlink whatever may subsequently appear under the same name.
pub(super) struct Area {
    root: PathBuf,
    dir: Id,
    epoch: u64,
    writer_started: bool,
    reader_started: bool,
    original: Option<Id>,
    prepared: Option<Id>,
    live_child: bool,
    cleaned: bool,
}

impl Area {
    pub(super) fn new() -> Self {
        static UNIQUE: AtomicU64 = AtomicU64::new(1);
        let n = UNIQUE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("aether-g584-{}-{n}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).expect("new private area");
        let dir = checked(fs::symlink_metadata(&root).unwrap(), true).unwrap();
        Self {
            root, dir, epoch: n * 2, writer_started: false, reader_started: false,
            original: None, prepared: None, live_child: false, cleaned: false,
        }
    }

    pub(super) fn writer_epoch(&self) -> u64 { self.epoch }

    pub(super) fn seed(&mut self, name: &str, bytes: &[u8]) {
        assert!(!self.live_child && matches!(name, LIVE | NEXT_FILE));
        let mut f = create(&self.root.join(name)).unwrap();
        let identity = regular(&f).unwrap();
        if name == LIVE { self.original = Some(identity); } else { self.prepared = Some(identity); }
        f.write_all(bytes).unwrap();
    }

    pub(super) fn linked(&mut self) {
        let path = self.root.join(LIVE);
        std::os::unix::fs::symlink(NEXT_FILE, &path).unwrap();
        self.original = Some(id(&fs::symlink_metadata(path).unwrap()));
    }

    pub(super) fn matches(&self, name: &str, expected: Option<&[u8]>, replaced: bool) {
        assert!(!self.live_child);
        let path = self.root.join(name);
        match expected {
            None => assert_eq!(fs::symlink_metadata(path).unwrap_err().kind(), io::ErrorKind::NotFound),
            Some(bytes) => {
                let f = open(&path).unwrap();
                let owner = if name == LIVE && !replaced { self.original } else { self.prepared };
                assert_eq!(Some(regular(&f).unwrap()), owner);
                // Includes one deliberate oversize specimen for U13.
                let mut actual = Vec::new();
                f.take((FILE_LIMIT + 2) as u64).read_to_end(&mut actual).unwrap();
                assert!(actual == bytes, "unexpected image");
            }
        }
    }

    pub(super) fn cleanup(&mut self) -> TestResult<()> {
        ensure(!self.live_child && checked(fs::symlink_metadata(&self.root)?, true)? == self.dir)?;
        for name in [NEXT_FILE, LIVE] {
            let path = self.root.join(name);
            let meta = match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            let found = Some(id(&meta));
            ensure(found == self.prepared || (name == LIVE && found == self.original))?;
            fs::remove_file(path)?;
        }
        fs::remove_dir(&self.root)?;
        self.cleaned = true;
        Ok(())
    }
}

impl Drop for Area {
    fn drop(&mut self) {
        if !self.cleaned && !self.live_child && self.cleanup().is_err() {
            eprintln!("G5 test cleanup incomplete");
            if !std::thread::panicking() { panic!("unowned or residual test entry"); }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(super) enum Tag {
    Hello = 1, Ready, Context, First, Second, Request, Previous, Target,
    Reached, Continue, Ack, Review, End,
    Current, Try, Result, Work, Decision, Release, Released,
}

impl Tag {
    fn limit(self) -> usize {
        match self {
            Self::Context | Self::First | Self::Second | Self::Request |
            Self::Previous | Self::Target | Self::Ack | Self::Review | Self::Current => DATA,
            _ => CONTROL,
        }
    }
}

#[derive(Default)]
pub(super) struct Budget {
    bytes: usize,
    frames: u8,
    // Optional narrower limits for the lock helpers. The original bounds always apply.
    limits: Option<(usize, u8, fn(Tag) -> usize)>,
}

impl Budget {
    pub(super) fn bounded(bytes: usize, frames: u8, limit: fn(Tag) -> usize) -> Self {
        Self { limits: Some((bytes, frames, limit)), ..Self::default() }
    }

    pub(super) fn header(&mut self, tag: Tag, len: usize) -> TestResult<[u8; HEADER]> {
        let frame = len.checked_add(HEADER).ok_or(Fault::Protocol)?;
        ensure(frame <= tag.limit() && frame <= LIMIT - self.bytes && self.frames < COUNT)?;
        if let Some((bytes, frames, max)) = self.limits {
            ensure(frame <= max(tag) && frame <= bytes - self.bytes && self.frames < frames)?;
        }
        self.bytes += frame;
        self.frames += 1;
        let [hi, lo] = (len as u16).to_be_bytes();
        Ok([b'G', b'5', b'8', b'4', self.frames, tag as u8, hi, lo])
    }
}

enum Task { Read(usize), Write(Vec<u8>), Eof }

// At most one outstanding I/O. A full pipe never blocks the supervisor.
// On timeout the supervisor reaps the child, which closes all opposite ends.
pub(super) struct Channel {
    tx: SyncSender<Task>,
    rx: Receiver<TestResult<Vec<u8>>>,
    budget: Budget,
    until: Instant,
    step: Instant,
}

impl Channel {
    pub(super) fn bounded(start: Instant, budget: Budget) -> Self {
        let mut pipe = Self::new(io::stdin(), io::stderr(), start);
        pipe.budget = budget;
        pipe
    }

    fn new(mut input: impl Read + Send + 'static, mut output: impl Write + Send + 'static,
           start: Instant) -> Self {
        let (tx, tasks) = mpsc::sync_channel(1);
        let (results, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            while let Ok(task) = tasks.recv() {
                let result = (|| -> TestResult<Vec<u8>> {
                    match task {
                        Task::Read(n) => {
                            let mut b = vec![0; n];
                            input.read_exact(&mut b)?;
                            Ok(b)
                        }
                        Task::Write(bytes) => {
                            output.write_all(&bytes)?;
                            output.flush()?;
                            Ok(Vec::new())
                        }
                        Task::Eof => {
                            ensure(input.read(&mut [0])? == 0)?;
                            Ok(Vec::new())
                        }
                    }
                })();
                if results.send(result).is_err() { break; }
            }
        });
        Self { tx, rx, budget: Budget::default(), until: start + LIFE, step: start + STEP }
    }

    fn io(&self, task: Task) -> TestResult<Vec<u8>> {
        let end = self.step.min(self.until);
        let left = end.checked_duration_since(Instant::now()).ok_or(Fault::Deadline)?;
        self.tx.try_send(task).map_err(|_| Fault::Protocol)?;
        let b = self.rx.recv_timeout(left).map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => Fault::Deadline,
            mpsc::RecvTimeoutError::Disconnected => Fault::Protocol,
        })??;
        if Instant::now() > end { return Err(Fault::Deadline); }
        Ok(b)
    }

    pub(super) fn next(&mut self) { self.step = self.until.min(Instant::now() + STEP); }

    pub(super) fn send(&mut self, tag: Tag, payload: &[u8]) -> TestResult<()> {
        let header = self.budget.header(tag, payload.len())?;
        let mut bytes = header.to_vec();
        bytes.extend_from_slice(payload);
        self.io(Task::Write(bytes))?;
        Ok(())
    }

    pub(super) fn receive(&mut self, tag: Tag) -> TestResult<Vec<u8>> {
        let h = self.io(Task::Read(HEADER))?;
        let len = u16::from_be_bytes([h[6], h[7]]) as usize;
        ensure(h == self.budget.header(tag, len)?)?;
        self.io(Task::Read(len))
    }

    // #86 negative fixture. A deliberately malformed header only, no arbitrary payload.
    pub(super) fn invalid_result_header(&mut self, length: bool) -> TestResult<()> {
        let mut h = self.budget.header(Tag::Result, 0)?;
        if length { h[7] = CONTROL as u8; } else { h[4] = 0; }
        self.io(Task::Write(h.to_vec()))?;
        Ok(())
    }

    pub(super) fn cut_ack(&mut self, payload: &[u8]) -> TestResult<()> {
        let mut frame = self.budget.header(Tag::Ack, payload.len())?.to_vec();
        frame.extend_from_slice(&payload[..payload.len() / 2]);
        self.io(Task::Write(frame))?;
        Ok(())
    }

    pub(super) fn pause(&mut self, stage: u8, file: Id) -> TestResult<()> {
        let mut info = vec![stage];
        file.put(&mut info);
        self.send(Tag::Reached, &info)?;
        ensure(self.receive(Tag::Continue)? == [stage])?;
        self.next();
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Role { Writer = 1, Reader = 2 }

const HELPER: &str = concat!(module_path!(), "::ledger_child");

#[test]
#[ignore = "only the bounded parent protocol can run a child"]
fn ledger_child() {
    // module_path! includes the crate name, libtest's exact filter does not.
    let start = Instant::now();
    let mut pipe = Channel::new(io::stdin(), io::stderr(), start);
    let mut run = || -> TestResult<()> {
        let hello = pipe.receive(Tag::Hello)?;
        let mut bytes = hello.as_slice();
        let role = u8::get(&mut bytes)?;
        let dir = Id::get(&mut bytes)?;
        let run = u64::get(&mut bytes)?;
        ensure(bytes.is_empty() && dir != ZERO && (2..u64::MAX - 200).contains(&run))?;
        ensure(role == Role::Writer as u8 || role == Role::Reader as u8)?;
        let cwd = std::env::current_dir()?;
        let suffix = format!("-{}", run / 2);
        ensure(cwd.file_name().and_then(|n| n.to_str()).is_some_and(|s|
            s.starts_with("aether-g584-") && s.ends_with(&suffix)))?;
        let parent = private_dir(dir)?;
        pipe.send(Tag::Ready, &hello)?;
        if role == Role::Writer as u8 {
            super::writer(&mut pipe, parent, run)
        } else {
            super::reader(&mut pipe)
        }
    };
    assert!(run().is_ok(), "private helper rejected protocol");
}

// Arm the guard immediately after spawn, including while setting up pipe I/O.
struct Running<'a> {
    child: Child,
    area: &'a mut Area,
    stopping: bool,
}

impl Running<'_> {
    fn reap(&mut self, kill: bool, end: Instant) -> TestResult<std::process::ExitStatus> {
        let mut sent = false;
        if kill {
            self.stopping = true;
            if self.child.try_wait()?.is_none() { sent = self.child.kill().is_ok(); }
        }
        loop {
            if let Some(code) = self.child.try_wait()? {
                self.area.live_child = false;
                if kill && !sent { return Err(Fault::Exit); }
                return Ok(code);
            }
            let left = end.checked_duration_since(Instant::now()).ok_or(Fault::Deadline)?;
            std::thread::park_timeout(left.min(Duration::from_millis(2)));
        }
    }
}

pub(super) struct Peer<'a> {
    pub(super) pipe: Channel,
    running: Running<'a>,
}

impl<'a> Peer<'a> {
    pub(super) fn spawn(area: &'a mut Area, role: Role) -> TestResult<Self> {
        ensure(!area.reader_started)?;
        let epoch = match role {
            Role::Writer => {
                ensure(!area.writer_started)?;
                area.writer_started = true;
                area.writer_epoch()
            }
            Role::Reader => {
                area.reader_started = true;
                area.writer_epoch() + 1
            }
        };
        let mut peer = Self::launch(area)?;
        let mut hello = vec![role as u8];
        peer.running.area.dir.put(&mut hello);
        epoch.put(&mut hello);
        peer.pipe.send(Tag::Hello, &hello)?;
        ensure(peer.pipe.receive(Tag::Ready)? == hello)?;
        peer.pipe.next();
        Ok(peer)
    }

    fn launch(area: &'a mut Area) -> TestResult<Self> {
        ensure(!area.live_child && !area.cleaned)?;
        ensure(checked(fs::symlink_metadata(&area.root)?, true)? == area.dir)?;
        let name = HELPER.split_once("::").ok_or(Fault::Protocol)?.1;
        let start = Instant::now();
        let child = Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", name, "--test-threads=1", "--no-capture"])
            .current_dir(&area.root).env_clear()
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
        area.live_child = true;
        let mut running = Running { child, area, stopping: false };
        let pipe = Channel::new(running.child.stderr.take().unwrap(),
            running.child.stdin.take().unwrap(), start);
        Ok(Self { pipe, running })
    }

    pub(super) fn reached(&mut self, stage: u8) -> TestResult<()> {
        let event = self.pipe.receive(Tag::Reached)?;
        let mut b = event.as_slice();
        ensure(u8::get(&mut b)? == stage)?;
        let file = Id::get(&mut b)?;
        ensure(b.is_empty())?;
        if stage == S2 {
            ensure(self.running.area.prepared.is_none() && file != ZERO)?;
            let p = self.running.area.root.join(NEXT_FILE);
            ensure(checked(fs::symlink_metadata(p)?, false)? == file)?;
            self.running.area.prepared = Some(file);
        } else {
            ensure(file == ZERO)?;
        }
        Ok(())
    }

    pub(super) fn resume(&mut self, stage: u8) -> TestResult<()> {
        self.pipe.send(Tag::Continue, &[stage])?;
        self.pipe.next();
        Ok(())
    }

    pub(super) fn interrupt(mut self) -> TestResult<()> {
        let status = self.running.reap(true, Instant::now() + REAP)?;
        ensure(status.signal() == Some(9))
    }

    pub(super) fn finish(mut self) -> TestResult<()> {
        self.pipe.io(Task::Eof)?;
        let status = self.running.reap(false, self.pipe.step.min(self.pipe.until))?;
        if status.success() { Ok(()) } else { Err(Fault::Exit) }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if self.area.live_child && !self.stopping {
            let _ = self.reap(true, Instant::now() + REAP);
        }
        if self.area.live_child {
            eprintln!("G5 child not reaped, retaining test directory");
        }
    }
}

#[test]
fn u14_frame_bounds_and_missing_helper_evidence() {
    let mut b = Budget::default();
    for _ in 0..COUNT { b.header(Tag::Reached, CONTROL - HEADER).unwrap(); }
    assert_eq!(b.header(Tag::Hello, 0), Err(Fault::Protocol));
    let mut b = Budget::default();
    for _ in 0..8 { b.header(Tag::Ack, DATA - HEADER).unwrap(); }
    assert_eq!(b.bytes, LIMIT);
    assert_eq!(b.header(Tag::Hello, 0), Err(Fault::Protocol));
    for (tag, size) in [(Tag::Hello, CONTROL), (Tag::Review, DATA), (Tag::Ack, usize::MAX)] {
        assert_eq!(Budget::default().header(tag, size), Err(Fault::Protocol));
    }
    // The same EOF as a zero-match libtest, even if its exit code was 0.
    let mut pipe = Channel::new(io::empty(), io::sink(), Instant::now());
    assert!(matches!(pipe.receive(Tag::Ready), Err(Fault::Io(io::ErrorKind::UnexpectedEof, _))));
    pipe.until = Instant::now();
    assert_eq!(pipe.send(Tag::Continue, &[]), Err(Fault::Deadline));
}

#[test]
fn u14_bad_handshake_reaped_without_file_access() {
    for (seq, tag, size) in [(2, Tag::Hello, 0), (1, Tag::Ready, 0),
                             (1, Tag::Hello, 255), (1, Tag::Hello, 25)] {
        let mut area = Area::new();
        area.seed(LIVE, b"untouched");
        let mut peer = Peer::launch(&mut area).unwrap();
        let mut bad = vec![b'G', b'5', b'8', b'4', seq, tag as u8, 0, size];
        if size == 25 {
            bad.push(3); // forbidden role
            peer.running.area.dir.put(&mut bad);
            peer.running.area.epoch.put(&mut bad);
        }
        peer.pipe.io(Task::Write(bad)).unwrap();
        let status = peer.running.reap(false, peer.pipe.step).unwrap();
        assert_eq!(status.code(), Some(101)); // failed libtest, never a successful child
        drop(peer);
        area.matches(LIVE, Some(b"untouched"), false);
        area.matches(NEXT_FILE, None, false);
        area.cleanup().unwrap();
    }
}

#[test]
fn u14_stalled_pipe_deadline_interrupts_only_the_tracked_writer() {
    let c = Case::usage(LOW);
    let mut area = Area::new();
    area.seed(LIVE, &c.live);
    let mut peer = Peer::spawn(&mut area, Role::Writer).unwrap();
    // The child is waiting for Context. Shorten just this simulated supervisor
    // deadline so the real blocked read cannot race the child's full timeout.
    peer.pipe.step = Instant::now() + Duration::from_millis(50);
    assert_eq!(peer.pipe.receive(Tag::Reached), Err(Fault::Deadline));
    peer.interrupt().unwrap();
    area.matches(LIVE, Some(&c.live), false);
    area.matches(NEXT_FILE, None, false);
    assert_eq!(reopen(&mut area, &c.evidence)[1], rejected(Reject::Continuity));
    area.cleanup().unwrap();
}

#[test]
fn u14_wrong_continue_reaps_failed_helper_on_both_sides_of_rename() {
    for cut in [S4, S5] {
        let mut c = Case::usage(LOW);
        let mut area = Area::new();
        area.seed(LIVE, &c.live);
        area.matches(LIVE, Some(&c.live), false);
        c.request.bind(area.writer_epoch());
        let mut peer = begin(&mut area, &c.evidence, &c.request, Injection::None).unwrap();
        for stage in STEPS {
            peer.reached(stage).unwrap();
            if stage == cut {
                peer.resume(stage + 1).unwrap();
                break;
            }
            peer.resume(stage).unwrap();
        }
        let status = peer.running.reap(false, peer.pipe.step).unwrap();
        assert_eq!(status.code(), Some(101));
        drop(peer);
        let after = cut == S5;
        area.matches(LIVE, Some(if after { &c.request.target } else { &c.live }), after);
        area.matches(NEXT_FILE, (!after).then_some(c.request.target.as_slice()), true);
        let pair = reopen(&mut area, &c.evidence);
        assert_eq!(pair[usize::from(!after)], rejected(Reject::Continuity));
        check(pair[usize::from(after)].unwrap(), after.then_some(145), None, 579, false);
        area.cleanup().unwrap();
    }
}
