//! A single supervisor owns the children. Each pipe direction has its own worker.
//! A blocked read (even half a header) or write never blocks the other lane's clock.
use super::*;
use super::super::process::Budget as FrameBudget;
use std::collections::VecDeque;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Instant;

pub(super) const P: usize = 0;
pub(super) const Q: usize = 1;
pub(super) const READER: usize = 2;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Load {
    pub(super) frames: u8,
    pub(super) bytes: usize,
}

const WRITER: Load = Load { frames: 43, bytes: 32_718 };
const PAIR: Load = Load { frames: 86, bytes: 65_436 };
const READ: Load = Load { frames: 8, bytes: 10_860 };
const CASE: Load = Load { frames: 94, bytes: 76_296 };

fn maximum(tag: Tag) -> usize {
    match tag {
        Tag::Context => HEADER + 3 + ATTEMPTS * (104 + 25 + 144),
        Tag::First | Tag::Second | Tag::Previous | Tag::Target | Tag::Current => HEADER + FILE_LIMIT,
        Tag::Request => HEADER + 1 + 139,
        Tag::Ack => HEADER + 1 + 139 + FILE_LIMIT,
        Tag::Review => HEADER + 1 + 294,
        _ => CONTROL,
    }
}

fn budget(reader: bool) -> FrameBudget {
    let cap = if reader { READ } else { WRITER };
    FrameBudget::bounded(cap.bytes, cap.frames, maximum)
}

impl Load {
    fn plus(self, more: Self, cap: Self) -> TestResult<Self> {
        ensure(more.frames <= cap.frames - self.frames && more.bytes <= cap.bytes - self.bytes)?;
        Ok(Self { frames: self.frames + more.frames, bytes: self.bytes + more.bytes })
    }
}

#[derive(Default)]
struct TrafficLog([Load; 3]);

impl TrafficLog {
    fn add(&mut self, who: usize, bytes: usize) -> TestResult<()> {
        let mut next = self.0;
        next[who] = next[who].plus(Load { frames: 1, bytes }, if who == READER { READ } else { WRITER })?;
        next[P].plus(next[Q], PAIR)?.plus(next[READER], CASE)?;
        self.0 = next;
        Ok(())
    }
}

// The directory name binds the case independently of the channel generation.
// The historical writer in the image is never a participant identifier.
#[derive(Clone, Copy)]
pub(super) struct Address {
    pub(super) case: u64,
    pub(super) dir: Id,
    pub(super) lock: Id,
}

impl Address {
    pub(super) fn epoch(self, who: usize) -> u64 { self.case * 3 + who as u64 }
    pub(super) fn name(self) -> String { format!("aether-g586-{}", self.case) }

    fn hello(self, who: usize) -> Vec<u8> {
        let mut b = vec![who as u8];
        self.case.put(&mut b);
        self.epoch(who).put(&mut b);
        self.dir.put(&mut b);
        if who != READER { self.lock.put(&mut b); }
        b
    }
}

const WRITER_HELPER: &str = concat!(module_path!(), "::lock_writer");
const READER_HELPER: &str = concat!(module_path!(), "::lock_reader");

fn helper(read: bool) -> TestResult<()> {
    let mut pipe = Channel::bounded(Instant::now(), budget(read));
    let hello = pipe.receive(Tag::Hello)?;
    let mut b = hello.as_slice();
    let who = usize::from(u8::get(&mut b)?);
    let case = u64::get(&mut b)?;
    let run = u64::get(&mut b)?;
    let dir = Id::get(&mut b)?;
    let lock = if read { ZERO } else { Id::get(&mut b)? };
    let addr = Address { case, dir, lock };
    ensure(b.is_empty() && dir != ZERO && (1..(u64::MAX - 204) / 3).contains(&case))?;
    ensure(who <= READER && (who == READER) == read && run == addr.epoch(who))?;
    let cwd = std::env::current_dir()?;
    ensure(cwd.file_name().and_then(|n| n.to_str()) == Some(addr.name().as_str()))?;
    let parent = private_dir(dir)?;
    pipe.send(Tag::Ready, &hello)?;
    pipe.next();
    if read { reader(&mut pipe) } else { contend(&mut pipe, parent, run, lock) }
}

#[test]
#[ignore = "private two-writer protocol"]
fn lock_writer() {
    // Keep stderr a binary channel on malformed commands. Exit status is
    // checked independently of EOF and cannot be mistaken for ExitHeld.
    if let Err(error) = helper(false) {
        std::process::exit(if error == Fault::Protocol { 76 } else { 78 });
    }
}

#[test]
#[ignore = "only after both writers are reaped"]
fn lock_reader() { helper(true).unwrap(); }

enum Event {
    Header([u8; HEADER]), Body(Vec<u8>), Eof, Written,
}

type Notice = (usize, TestResult<Event>);

struct Link {
    writer: SyncSender<Vec<u8>>,
    grant: SyncSender<usize>,
    budget: FrameBudget,
    expected: VecDeque<Tag>,
    reading: Option<Tag>,
    replies: VecDeque<(Tag, Vec<u8>)>,
    writing: bool,
    ending: bool,
    eof: bool,
    step: Instant,
}

impl Link {
    fn connect(child: &mut Child, who: usize, tx: SyncSender<Notice>, step: Instant)
        -> TestResult<Self>
    {
        let mut input = child.stderr.take().ok_or(Fault::Protocol)?;
        let mut output = child.stdin.take().ok_or(Fault::Protocol)?;
        let (writer, writes) = mpsc::sync_channel::<Vec<u8>>(1);
        let (grant, sizes) = mpsc::sync_channel::<usize>(1);
        let done = tx.clone();
        std::thread::Builder::new().spawn(move || {
            while let Ok(data) = writes.recv() {
                let result = output.write_all(&data).and_then(|_| output.flush())
                    .map(|_| Event::Written).map_err(Fault::from);
                let failed = result.is_err();
                if done.send((who, result)).is_err() || failed { break; }
            }
        })?;
        std::thread::Builder::new().spawn(move || {
            let mut read = || -> TestResult<()> {
                loop {
                    let mut h = [0; HEADER];
                    if input.read(&mut h[..1])? == 0 {
                        let _ = tx.send((who, Ok(Event::Eof)));
                        break;
                    }
                    input.read_exact(&mut h[1..])?;
                    if tx.send((who, Ok(Event::Header(h)))).is_err() { break; }
                    // Only the supervisor can grant this allocation, after checking
                    // the tag, sequence and ALL byte/frame budgets.
                    let Ok(n) = sizes.recv() else { break };
                    let mut data = vec![0; n];
                    input.read_exact(&mut data)?;
                    if tx.send((who, Ok(Event::Body(data)))).is_err() { break; }
                }
                Ok(())
            };
            if let Err(e) = read() { let _ = tx.send((who, Err(e))); }
        })?;
        Ok(Self { writer, grant, budget: budget(who == READER), expected: VecDeque::new(),
            reading: None, replies: VecDeque::new(), writing: false, ending: false,
            eof: false, step })
    }
}

pub(super) struct Group {
    children: [Option<Child>; 3],
    links: [Option<Link>; 3],
    status: [Option<ExitStatus>; 3],
    tx: SyncSender<Notice>,
    rx: Receiver<Notice>,
    traffic: TrafficLog,
    until: Instant,
    reap_by: Option<Instant>,
}

impl Group {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::sync_channel(8);
        Self { children: [None, None, None], links: [None, None, None], status: [None; 3],
            tx, rx, traffic: TrafficLog::default(), until: Instant::now() + LIFE, reap_by: None }
    }

    pub(super) fn idle(&self) -> bool { self.children.iter().all(Option::is_none) }

    pub(super) fn start(&mut self, who: usize, root: &Path, addr: Address, fail_setup: bool)
        -> TestResult<()>
    {
        ensure(self.children[who].is_none() && self.status[who].is_none())?;
        ensure(checked(fs::symlink_metadata(root)?, true)? == addr.dir)?;
        let start = Instant::now();
        let helper = if who == READER {
            ensure(self.idle())?;
            self.until = start + LIFE;
            self.reap_by = None;
            READER_HELPER
        } else {
            ensure(self.children[READER].is_none() && self.status[READER].is_none())?;
            WRITER_HELPER
        };
        let name = helper.split_once("::").ok_or(Fault::Protocol)?.1;
        let child = Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", name, "--test-threads=1", "--no-capture"])
            .current_dir(root).env_clear().stdin(Stdio::piped())
            .stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
        self.children[who] = Some(child); // Arm before taking either pipe.
        if fail_setup { return Err(Fault::Injected); }
        self.links[who] = Some(Link::connect(self.children[who].as_mut().unwrap(),
            who, self.tx.clone(), start + STEP)?);
        let hello = addr.hello(who);
        self.send(who, Tag::Hello, &hello, &[Tag::Ready])?;
        ensure(self.recv(who, Tag::Ready)? == hello)?;
        self.advance(who)
    }

    fn link(&mut self, who: usize) -> TestResult<&mut Link> {
        self.links[who].as_mut().ok_or(Fault::Protocol)
    }

    fn deadline(&self) -> Instant {
        self.links.iter().flatten().fold(self.until, |d, l| d.min(l.step))
    }

    fn clock(&self) -> TestResult<()> {
        if Instant::now() >= self.deadline() { Err(Fault::Deadline) } else { Ok(()) }
    }

    pub(super) fn advance(&mut self, who: usize) -> TestResult<()> {
        self.clock()?;
        self.link(who)?.step = Instant::now() + STEP;
        Ok(())
    }

    // Each direction posts to the same bounded queue. Even a lane that isn't
    // being awaited can immediately fail the exchange. Never renew its clock.
    fn event(&mut self, (who, message): Notice) -> TestResult<()> {
        if self.status[who].is_some() { return Ok(()); } // intentional stop already reaped
        let link = self.links[who].as_mut().ok_or(Fault::Protocol)?;
        match message? {
            Event::Written => {
                ensure(link.writing)?;
                link.writing = false;
            }
            Event::Header(h) => {
                let tag = link.expected.pop_front().ok_or(Fault::Protocol)?;
                let n = usize::from(u16::from_be_bytes([h[6], h[7]]));
                ensure(!link.eof && link.reading.is_none() && link.budget.header(tag, n)? == h)?;
                self.traffic.add(who, HEADER + n)?;
                link.reading = Some(tag);
                link.grant.try_send(n).map_err(|_| Fault::Protocol)?;
            }
            Event::Body(data) => {
                let tag = link.reading.take().ok_or(Fault::Protocol)?;
                link.replies.push_back((tag, data));
            }
            Event::Eof => {
                if !link.ending || !link.expected.is_empty() || link.reading.is_some() {
                    return Err(Fault::Exit);
                }
                link.eof = true;
            }
        }
        Ok(())
    }

    pub(super) fn limit(&self, who: usize) -> Instant { self.links[who].as_ref().unwrap().step }

    pub(super) fn wait_for_fault(&mut self) -> Fault {
        loop {
            if let Err(e) = self.pump() { return e; }
        }
    }

    fn pump(&mut self) -> TestResult<()> {
        let left = self.deadline().checked_duration_since(Instant::now()).ok_or(Fault::Deadline)?;
        let event = self.rx.recv_timeout(left).map_err(|_| Fault::Deadline)?;
        self.clock()?;
        self.event(event)
    }

    pub(super) fn flush(&mut self, who: usize) -> TestResult<()> {
        while self.link(who)?.writing { self.pump()?; }
        self.clock()
    }

    pub(super) fn send(&mut self, who: usize, tag: Tag, data: &[u8], expect: &[Tag]) -> TestResult<()> {
        self.flush(who)?;
        let link = self.links[who].as_mut().unwrap();
        ensure(!link.ending && link.expected.is_empty() && link.reading.is_none() && link.replies.is_empty())?;
        let h = link.budget.header(tag, data.len())?;
        self.traffic.add(who, HEADER + data.len())?;
        link.expected.extend(expect);
        link.ending = expect.last() == Some(&Tag::End);
        link.writing = true;
        link.writer.try_send([h.as_slice(), data].concat()).map_err(|_| Fault::Protocol)
    }

    pub(super) fn recv(&mut self, who: usize, tag: Tag) -> TestResult<Vec<u8>> {
        self.clock()?;
        loop {
            if let Some((got, data)) = self.link(who)?.replies.pop_front() {
                ensure(got == tag)?;
                return Ok(data);
            }
            self.pump()?;
        }
    }

    // Route both channels while waiting for the OS, including the small gap
    // between a normal EOF and wait status. Only try_wait removes a Child.
    fn poll(&mut self, who: usize) -> TestResult<bool> {
        let Some(child) = &mut self.children[who] else { return Ok(true) };
        let Some(status) = child.try_wait()? else { return Ok(false) };
        self.status[who] = Some(status);
        self.children[who] = None;
        self.links[who] = None;
        Ok(true)
    }

    pub(super) fn finish(&mut self, who: usize) -> TestResult<()> {
        ensure(self.recv(who, Tag::End)?.is_empty())?;
        self.flush(who)?;
        while !self.link(who)?.eof { self.pump()?; }
        let end = self.deadline();
        while !self.poll(who)? {
            self.clock()?;
            if let Ok(event) = self.rx.recv_timeout(std::time::Duration::from_millis(1)) {
                self.event(event)?;
            }
        }
        ensure(Instant::now() <= end)?;
        ensure(self.status[who].unwrap().code() == Some(0))
    }

    pub(super) fn cut(&mut self, who: usize) -> TestResult<()> {
        self.clock()?;
        let end = (Instant::now() + REAP).min(self.deadline());
        let child = self.children[who].as_mut().ok_or(Fault::Exit)?;
        child.kill()?;
        while !self.poll(who)? {
            if Instant::now() >= end { return Err(Fault::Deadline); }
            if let Ok(event) = self.rx.recv_timeout(std::time::Duration::from_millis(1)) {
                if event.0 != who { self.event(event)?; }
            }
        }
        ensure(Instant::now() <= end && self.status[who].unwrap().signal() == Some(9))
    }

    // A fault cancels BOTH lanes before either wait. Drop cannot renew this budget.
    pub(super) fn stop(&mut self) -> TestResult<()> {
        if self.idle() { return Ok(()); }
        let end = *self.reap_by.get_or_insert_with(|| (Instant::now().min(self.until)) + REAP);
        for child in self.children.iter_mut().flatten() {
            if !matches!(child.try_wait(), Ok(Some(_))) { let _ = child.kill(); }
        }
        loop {
            for who in [P, Q, READER] { let _ = self.poll(who); }
            if Instant::now() > end { return Err(Fault::Deadline); }
            if self.idle() { return Ok(()); }
            std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
    }

    pub(super) fn status(&self, who: usize) -> Option<ExitStatus> { self.status[who] }
    pub(super) fn loads(&self) -> [Load; 3] { self.traffic.0 }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.stop().is_err() { eprintln!("G586 reap unconfirmed, retain area"); }
    }
}

#[test]
fn role_and_case_limits_include_headers() {
    // Tie the bounds to the actual encoders, not just to a table of constants.
    let mut c = Case::settle(LOW);
    c.evidence.history = periods();
    c.evidence.proofs = vec![AUTHORIZED; ATTEMPTS];
    let image = full();
    c.evidence.a = Witness(image.clone());
    c.evidence.b = Witness(image);
    c.evidence.transmit(|tag, data| ensure(HEADER + data.len() == maximum(tag))).unwrap();
    let mut key = vec![0];
    c.request.key.put(&mut key);
    assert_eq!(HEADER + key.len(), maximum(Tag::Request));
    let ack = SaveAck { completed: S6, key: c.request.key, target: encode(&c.evidence.b.0).unwrap() };
    assert_eq!(HEADER + ack.frame().len(), maximum(Tag::Ack));
    let mut result = vec![1];
    Audit { header: c.evidence.a.0.header, original: c.evidence.a.0.rows[0].original,
        estimate: Some(145), billed: Some(150), effective: 150, hold: 579, exceeded: false,
        outstanding: false, adjustments: 1 }.put(&mut result);
    assert_eq!(HEADER + result.len(), maximum(Tag::Review));

    for (tag, cap) in [(Tag::Try, 128), (Tag::Context, 830), (Tag::First, 4520),
        (Tag::Second, 4520), (Tag::Previous, 4520), (Tag::Target, 4520),
        (Tag::Current, 4520), (Tag::Request, 148), (Tag::Ack, 4660), (Tag::Review, 303)]
    {
        assert_eq!(maximum(tag), cap);
        let mut b = budget(false);
        assert_eq!(b.header(tag, cap + 1 - HEADER), Err(Fault::Protocol));
        b.header(tag, cap - HEADER).unwrap();
    }
    let mut totals = TrafficLog::default();
    for who in [P, Q, READER] {
        let mut b = budget(who == READER);
        let mut frame = |tag| {
            b.header(tag, maximum(tag) - HEADER).unwrap();
            totals.add(who, maximum(tag)).unwrap();
        };
        for _ in 0..if who == READER { 3 } else { 35 } { frame(Tag::Hello); }
        for tag in [Tag::Context, Tag::First, Tag::Second] { frame(tag); }
        if who == READER {
            frame(Tag::Review);
            frame(Tag::Review);
        } else {
            for tag in [Tag::Previous, Tag::Target, Tag::Current, Tag::Request, Tag::Ack] { frame(tag); }
        }
        assert_eq!(b.header(Tag::Hello, 0), Err(Fault::Protocol));
        assert_eq!(totals.add(who, HEADER), Err(Fault::Protocol));
    }
    assert_eq!(totals.0, [WRITER, WRITER, READ]);
    assert_eq!(WRITER.plus(WRITER, PAIR).unwrap(), PAIR);
    assert_eq!(PAIR.plus(READ, CASE).unwrap(), CASE);
    for cap in [WRITER, PAIR, READ, CASE] {
        for plus in [Load { frames: 1, bytes: 0 }, Load { frames: 0, bytes: 1 }] {
            assert_eq!(cap.plus(plus, cap), Err(Fault::Protocol));
        }
    }
}
