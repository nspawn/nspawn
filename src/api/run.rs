//! run, attached: a machine's output, end and exit code, and a terminal or an
//! input for an app's program (src/attach.rs). The end comes from the unit's
//! PropertiesChanged, which carries the exit status as it was (a later read can race a
//! restart); the output comes from the journal, so `logs` has it too, unless the
//! machine's log driver is none: then it comes straight from the program.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use zbus::zvariant::OwnedValue;

use crate::systemd::Systemd;

/// How the unit's main process ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ending {
    /// CLD_EXITED (1), CLD_KILLED (2) or CLD_DUMPED (3).
    pub code: i32,
    pub status: i32,
    /// The unit's Result=, "oom-kill" among them.
    pub result: String,
}

pub const CLD_EXITED: i32 = 1;
const CLD_KILLED: i32 = 2;
const CLD_DUMPED: i32 = 3;
/// What systemd-nspawn exits with when the machine asked for a reboot.
pub(crate) const REBOOT: i32 = 133;

/// The exit code: the program's, or 128 plus the signal it died of. Under the stub init
/// (`stub`) systemd-nspawn reports 255 for any signal that killed the program; a program
/// that is PID 1 killed by a signal, and a SIGKILL of the whole machine on 259 and newer,
/// end it with 1; so the signal nspawn itself sent decides.
pub fn exit_code(ending: &Ending, sent: Option<i32>, stub: bool) -> i32 {
    if ending.result == "oom-kill" {
        return 128 + 9;
    }
    match ending.code {
        CLD_EXITED if ending.status == 255 && stub => sent.map_or(255, |s| 128 + s),
        CLD_EXITED if ending.status == 1 && sent == Some(9) => 128 + 9,
        CLD_EXITED => ending.status,
        CLD_KILLED | CLD_DUMPED => 128 + ending.status,
        _ => 125,
    }
}

/// Whether a unit's ActiveState and SubState say it stopped: inactive or failed, and not
/// on its way to a restart, which systemd passes through as dead-before-auto-restart or
/// failed-before-auto-restart.
pub fn unit_stopped(active: Option<&str>, sub: Option<&str>) -> bool {
    matches!(active, Some("inactive" | "failed"))
        && !sub.is_some_and(|sub| sub.ends_with("-before-auto-restart"))
}

/// A task aborted when this goes.
struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

/// A run's unit, watched from before its start.
pub struct UnitWatch {
    unit: String,
    changes: zbus::fdo::PropertiesChangedStream,
    main: MainProcess,
}

/// What the watch of a run knows of the unit's main process, from its changes.
#[derive(Debug, Default)]
struct MainProcess {
    /// When the main process of the unit's run before this one started (0 for none):
    /// systemd announces that run's ending again as it takes the new start, a unit that
    /// failed staying loaded with it.
    earlier: u64,
    pid: u32,
    code: i32,
    status: i32,
    result: String,
    /// The last run exited 133 (reboot): the next one is followed, unless the unit stops
    /// instead (run --rm resets RestartForceExitStatus=).
    rebooting: bool,
}

type Changed<'a> = HashMap<&'a str, zbus::zvariant::Value<'a>>;

impl MainProcess {
    fn of_earlier_run(&self, started_usec: Option<u64>) -> bool {
        self.earlier != 0 && started_usec == Some(self.earlier)
    }

    /// The main PID read after the start, in case its signal came first, with when that
    /// process started: the earlier run's is not this one's.
    fn saw(&mut self, pid: u32, started_usec: u64) -> u32 {
        if self.of_earlier_run(Some(started_usec)) {
            return 0;
        }
        if pid != 0 && self.pid == 0 {
            self.pid = pid;
        }
        pid
    }

    /// A change of the unit's Unit interface: the end of a reboot the unit did not follow.
    fn unit_changed(&self, changed: &Changed<'_>) -> Option<Ending> {
        let state = |key: &str| changed.get(key).and_then(|v| <&str>::try_from(v).ok());
        (self.rebooting && unit_stopped(state("ActiveState"), state("SubState"))).then(|| Ending {
            code: CLD_EXITED,
            status: REBOOT,
            result: self.result.clone(),
        })
    }

    /// A change of the unit's Service interface: the ending, once the main process of
    /// this run ended. A reboot (133) that systemd restarts is not an end.
    fn service_changed(&mut self, changed: &Changed<'_>) -> Option<Ending> {
        let started = changed
            .get("ExecMainStartTimestampMonotonic")
            .and_then(|v| u64::try_from(v).ok());
        if self.of_earlier_run(started) {
            return None;
        }
        let get_i32 = |key: &str| changed.get(key).and_then(|v| i32::try_from(v).ok());
        if let Some(pid) = changed
            .get("ExecMainPID")
            .and_then(|v| u32::try_from(v).ok())
        {
            if pid != 0 && pid != self.pid {
                self.pid = pid;
                self.code = 0;
                self.status = 0;
                self.rebooting = false;
            }
        }
        if let Some(code) = get_i32("ExecMainCode") {
            self.code = code;
        }
        if let Some(status) = get_i32("ExecMainStatus") {
            self.status = status;
        }
        if let Some(result) = changed.get("Result").and_then(|v| <&str>::try_from(v).ok()) {
            self.result = result.to_string();
        }
        if self.code == 0 || self.pid == 0 {
            return None;
        }
        if self.code == CLD_EXITED && self.status == REBOOT {
            self.code = 0;
            self.rebooting = true;
            return None;
        }
        Some(Ending {
            code: self.code,
            status: self.status,
            result: self.result.clone(),
        })
    }
}

impl UnitWatch {
    pub async fn new(sd: &Systemd, unit: &str) -> Result<Self> {
        // systemd only sends a unit's changes while someone subscribed.
        sd.subscribe().await?;
        let path = sd.unit_path(unit).await?;
        let earlier = sd.exec_main_start_usec(unit).await.unwrap_or(0);
        let proxy = zbus::fdo::PropertiesProxy::builder(sd.connection())
            .destination("org.freedesktop.systemd1")?
            .path(path)?
            .build()
            .await
            .with_context(|| format!("watching {unit}"))?;
        let changes = proxy
            .receive_properties_changed()
            .await
            .with_context(|| format!("watching {unit}"))?;
        Ok(UnitWatch {
            unit: unit.to_string(),
            changes,
            main: MainProcess {
                earlier,
                ..MainProcess::default()
            },
        })
    }

    /// The main PID read after the start, in case its signal came first, with when that
    /// process started; 0 when it is still the earlier run's.
    pub fn saw(&mut self, pid: u32, started_usec: u64) -> u32 {
        self.main.saw(pid, started_usec)
    }

    /// Waits, for a while at most, until the unit is through with the hooks after its
    /// run's end (ExecStopPost=), which release what the machine held: until then it
    /// reads as closing. A machine of run --rm is removed after that, by a unit of its
    /// own.
    pub async fn down(&mut self, sd: &Systemd) {
        let down = async {
            if !sd
                .unit_status(&self.unit)
                .await
                .is_ok_and(|state| state.shutting_down())
            {
                return;
            }
            while let Some(signal) = self.changes.next().await {
                let Ok(args) = signal.args() else { continue };
                if args.interface_name().as_str() != "org.freedesktop.systemd1.Unit" {
                    continue;
                }
                let active = args
                    .changed_properties()
                    .get("ActiveState")
                    .and_then(|v| <&str>::try_from(v).ok());
                if active.is_some_and(|active| active != "deactivating") {
                    return;
                }
            }
        };
        let _ = tokio::time::timeout(crate::api::wait::SETTLING, down).await;
    }

    /// Waits for the main process of this run to end.
    pub async fn ended(&mut self) -> Result<Ending> {
        while let Some(signal) = self.changes.next().await {
            let Ok(args) = signal.args() else { continue };
            let changed: &Changed<'_> = args.changed_properties();
            let ending = match args.interface_name().as_str() {
                "org.freedesktop.systemd1.Unit" => self.main.unit_changed(changed),
                "org.freedesktop.systemd1.Service" => self.main.service_changed(changed),
                _ => None,
            };
            if let Some(ending) = ending {
                return Ok(ending);
            }
        }
        bail!("lost the signals of {}", self.unit)
    }
}

/// The journal's current cursor, for a follower to start after; None without a journal.
pub async fn journal_cursor(namespace: Option<&str>) -> Option<String> {
    let mut argv = vec!["--lines=0", "--show-cursor", "--quiet", "--no-pager"];
    let namespace = namespace.map(|ns| format!("--namespace={ns}"));
    argv.extend(namespace.as_deref());
    let output = tokio::process::Command::new("journalctl")
        .args(argv)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("-- cursor: "))
        .map(|c| c.trim().to_string())
}

/// Where a follower starts reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowFrom<'a> {
    /// After a cursor, or at the journal's end without one.
    After(Option<&'a str>),
    /// At a time, unix microseconds.
    Since(u64),
}

/// journalctl's arguments for what a unit's processes write, from `from` on, in the
/// system's journal or in `namespace`.
pub fn follower_arguments(
    unit: &str,
    from: FollowFrom<'_>,
    namespace: Option<&str>,
) -> Vec<String> {
    let mut argv = vec![
        "--no-pager".to_string(),
        "--quiet".to_string(),
        // --all: journalctl writes a field over 4096 bytes as null otherwise, and the
        // long line would be lost.
        "--all".to_string(),
        "--output=json".to_string(),
        "--follow".to_string(),
    ];
    if let Some(namespace) = namespace {
        argv.push(format!("--namespace={namespace}"));
    }
    match from {
        FollowFrom::After(Some(cursor)) => argv.push(format!("--after-cursor={cursor}")),
        FollowFrom::After(None) => argv.push("--lines=0".to_string()),
        FollowFrom::Since(usec) => argv.push(format!(
            "--since=@{}.{:06}",
            usec / 1_000_000,
            usec % 1_000_000
        )),
    }
    argv.push(format!("_SYSTEMD_UNIT={unit}"));
    argv.push("_TRANSPORT=stdout".to_string());
    argv
}

/// A journal entry's message as bytes. journalctl writes a message with control
/// characters or invalid UTF-8 as an array of numbers. A line systemd-nspawn relays from
/// a console's terminal ends in the one CR the terminal added before its newline, which
/// goes; a program writing into the stream itself (--console=pipe) keeps its bytes.
pub fn message_bytes(entry: &Value) -> Option<Vec<u8>> {
    let mut bytes = match entry.get("MESSAGE")? {
        Value::String(text) => text.clone().into_bytes(),
        Value::Array(items) => items
            .iter()
            .map(|n| n.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect::<Option<Vec<u8>>>()?,
        _ => return None,
    };
    if entry.get("_COMM").and_then(Value::as_str) == Some("systemd-nspawn")
        && entry.get("_LINE_BREAK").is_none()
        && bytes.last() == Some(&b'\r')
    {
        bytes.pop();
    }
    Some(bytes)
}

/// What ended a message's line in the stream: a newline, unless journald says it broke
/// the line for another reason (a NUL, its line length limit, the stream's end, another
/// writer), so that the output reads back byte for byte.
pub fn line_end(entry: &Value) -> &'static [u8] {
    match entry.get("_LINE_BREAK").and_then(Value::as_str) {
        None => b"\n",
        Some("nul") => b"\0",
        Some(_) => b"",
    }
}

/// Whether an entry is the machine's output rather than a hook's (`nspawn network`).
/// With --console=pipe the program's processes, or the relay of their output
/// (`nspawn-relay`), write into the stream themselves, so the writer's name tells them
/// apart, not the PID.
fn from_machine(entry: &Value) -> bool {
    entry.get("_COMM").and_then(Value::as_str) != Some("nspawn")
}

/// Copies the machine's output into `out`, a line at a time. Started before the machine:
/// journalctl can take long to start on a big journal, and a quick program would end
/// before it read anything.
pub struct Follower {
    /// How long the copy may go on after the end, once it is told of it.
    stop: tokio::sync::watch::Sender<Option<Duration>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Follower {
    fn drop(&mut self) {
        // journalctl goes with the task (kill_on_drop).
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Follower {
    /// In a journal `namespace` only the machine writes: the hooks' messages stay in the
    /// system's journal.
    pub fn start(
        unit: &str,
        from: FollowFrom<'_>,
        namespace: Option<&str>,
        out: OwnedFd,
    ) -> Result<Self> {
        let everything = namespace.is_some();
        let mut out = tokio::net::unix::pipe::Sender::from_owned_fd(out)
            .context("preparing the output's pipe")?;
        let mut child = tokio::process::Command::new("journalctl")
            .args(follower_arguments(unit, from, namespace))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("running journalctl")?;
        let entries = child.stdout.take().context("journalctl has no output")?;
        let (stop, mut stopping) = tokio::sync::watch::channel(None);
        let task = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(entries).lines();
            // After the end: at least half a second, for what journald still has to take
            // from the stream, then until 300 ms pass without a line, within the time
            // the end allows.
            let quiet = Duration::from_millis(300);
            let mut last_line = tokio::time::Instant::now();
            let mut floor = tokio::time::Instant::now();
            let mut deadline: Option<tokio::time::Instant> = None;
            loop {
                let wait = match deadline {
                    Some(deadline) => (last_line + quiet).max(floor).min(deadline),
                    None => tokio::time::Instant::now() + Duration::from_secs(3600),
                };
                // The end is heard at once, and a line that is there goes before the
                // quiet that would end the copy: a reader that is slow to take the lines
                // makes no quiet.
                tokio::select! {
                    biased;
                    changed = stopping.changed(), if deadline.is_none() => {
                        let within = match changed {
                            Ok(()) => *stopping.borrow(),
                            Err(_) => Some(Duration::from_secs(3)),
                        };
                        if let Some(within) = within {
                            let now = tokio::time::Instant::now();
                            deadline = Some(now + within);
                            floor = now + Duration::from_millis(500);
                            last_line = now;
                        }
                    }
                    line = lines.next_line() => {
                        let Ok(Some(line)) = line else { break };
                        last_line = tokio::time::Instant::now();
                        let Ok(entry) = serde_json::from_str::<Value>(&line) else { continue };
                        if !everything && !from_machine(&entry) {
                            continue;
                        }
                        let Some(mut bytes) = message_bytes(&entry) else { continue };
                        bytes.extend_from_slice(line_end(&entry));
                        if out.write_all(&bytes).await.is_err() {
                            break;
                        }
                        last_line = tokio::time::Instant::now();
                    }
                    _ = tokio::time::sleep_until(wait), if deadline.is_some() => break,
                }
            }
            let _ = child.kill().await;
        });
        Ok(Follower {
            stop,
            task: Some(task),
        })
    }

    /// Ends the copy once the output has been quiet for a moment, three seconds at
    /// most, and closes the pipe.
    pub async fn finish(self) {
        self.finish_within(Duration::from_secs(3)).await;
    }

    /// `finish`, the copy going on for at most `within`: what journalctl still has to
    /// read of a long output.
    pub async fn finish_within(mut self, within: Duration) {
        let _ = self.stop.send(Some(within));
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

/// Starts journald's `namespace`, so that its files are there to be read or followed
/// before a machine first writes to it.
pub async fn ensure_journal_namespace(sd: &Systemd, namespace: &str) -> Result<()> {
    sd.start_unit(&format!("systemd-journald@{namespace}.service"))
        .await
        .with_context(|| format!("starting journald's {namespace} namespace"))
}

/// The terminal an attached run gives the program of an app (run -t).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminal {
    pub rows: u16,
    pub cols: u16,
    pub term: String,
}

pub struct RunRequest {
    pub start: crate::api::machines::StartRequest,
    pub terminal: Option<Terminal>,
    /// The caller's standard input, for the program of an app (-i without -t).
    pub stdin: Option<OwnedFd>,
    /// Without a terminal, the output goes to the caller as the program writes it rather
    /// than through the journal, which drops empty lines and reads a leading `<N>` as a
    /// priority.
    pub straight: bool,
}

/// A machine started for an attached run.
pub struct Attached {
    pub name: String,
    pub app: bool,
    /// The app's program runs as PID 1 of the machine rather than under the stub init.
    pub pid1: bool,
    /// The terminal's master for the caller (-t).
    pub terminal: Option<OwnedFd>,
    /// The service's copy, so that the terminal stays open until the machine is stopped
    /// should the caller go (systemd-nspawn SIGKILLs the machine on a hangup).
    keep: Option<OwnedFd>,
    /// Where the caller reads the output (without -t).
    pub output: Option<OwnedFd>,
    follower: Option<Follower>,
    /// The service's copy of the read end of an output that bypasses the journal, read
    /// and dropped once the caller goes, or the program would block on a full pipe.
    drain: Option<OwnedFd>,
    watch: UnitWatch,
    /// The main process, as the process object's PID.
    pub main_pid: u32,
}

/// Starts a machine attached: terminal or input handed over, end watched, output
/// followed, all set up before the start.
pub async fn attach(
    ctx: &crate::api::Context,
    request: RunRequest,
    report: crate::api::Report<'_>,
) -> Result<Attached> {
    let name = request.start.name.clone();
    crate::reference::validate_machine_name(&name)?;
    let record = ctx.store.load_image(&name)?.ok_or_else(|| {
        crate::api::FailureKind::NoSuchMachine.error(format!(
            "no machine named {name}; nspawn run makes one from an image"
        ))
    })?;
    let app = record.mode == crate::oci::Mode::App;
    if !app && (request.terminal.is_some() || request.stdin.is_some() || request.straight) {
        bail!("{name} boots an init system; its console is shown without -i and -t, and a shell comes with -it");
    }
    // The log driver the start is about to set, the one given here among them.
    let mut tuning = record.tuning.clone();
    request.start.tuning.apply(&mut tuning)?;
    let drops = tuning.drops_output();
    if !app && drops {
        bail!("{name} drops its console with --log-driver none, so an attached run would show nothing; run it with -d, or give it --log-driver journal");
    }
    let sd = ctx.sd().await?;
    let unit = format!("systemd-nspawn@{name}.service");
    // A run whose program ended keeps its machine until its unit's stop hooks are done,
    // and a wait for its end answers before that: the next start waits for it, as a
    // start without a run does.
    let logs = crate::api::machines::logs_hint(&name, Some(&record));
    crate::api::machines::wait_for_previous(sd, &name, &unit, record.under_stub_init(), &logs)
        .await?;
    // Refused before binding: the socket would replace the one an earlier run waits on.
    if ctx.store.is_starting(&name) || sd.machine_exists(&name).await? {
        let kind = if crate::api::machines::frozen(sd, &name).await {
            crate::api::FailureKind::Paused
        } else {
            crate::api::FailureKind::AlreadyRunning
        };
        return Err(kind.error(format!("machine {name} is already running")));
    }
    let mut straight = None;
    let (mode, handed, keep, terminal) = match (&request.terminal, request.stdin) {
        (Some(t), _) => {
            let (master, slave) = crate::nsenter::host_pty(t.rows, t.cols)?;
            let keep = master
                .try_clone()
                .context("keeping the terminal's master")?;
            (
                Some(crate::attach::Mode::Tty {
                    term: t.term.clone(),
                }),
                vec![slave],
                Some(keep),
                Some(master),
            )
        }
        (None, stdin) if drops || request.straight => {
            let (read, write) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)
                .context("creating the output's pipe")?;
            straight = Some(read);
            let mode = crate::attach::Mode::Output {
                stdin: stdin.is_some(),
            };
            (
                Some(mode),
                [Some(write), stdin].into_iter().flatten().collect(),
                None,
                None,
            )
        }
        (None, Some(stdin)) => (Some(crate::attach::Mode::Stdin), vec![stdin], None, None),
        (None, None) => (None, Vec::new(), None, None),
    };
    // The program asks once the unit runs it, after the machines it depends on are
    // ready, for as long as that takes: the start's own end bounds the wait then.
    // Records read without the lock: one that goes meanwhile only shortens the wait.
    let records = ctx.store.list_images().unwrap_or_default();
    let ask_within = if tuning
        .depends_on
        .iter()
        .any(|d| d.condition.waits() || crate::api::dependencies::waits(&records, &d.name))
    {
        Duration::from_secs(86_400)
    } else {
        Duration::from_secs(120)
    };
    // Ended with this call whichever way it goes: left listening, it would hold the
    // socket of the name and the client's descriptors for as long as it waits.
    let mut handover = AbortOnDrop(match mode {
        Some(mode) => {
            let listener = crate::attach::Listener::bind(&name)?;
            Some(tokio::spawn(async move {
                listener.hand_over(&mode, &handed, ask_within).await
            }))
        }
        None => None,
    });
    let drain = match &straight {
        Some(read) => Some(read.try_clone().context("keeping the output's pipe")?),
        None => None,
    };
    let (output, follower) = if let Some(read) = straight {
        (Some(read), None)
    } else if terminal.is_none() {
        let namespace = tuning.journal_namespace();
        if let Some(namespace) = namespace {
            ensure_journal_namespace(sd, namespace).await?;
        }
        let cursor = journal_cursor(namespace).await;
        let (read, write) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)
            .context("creating the output's pipe")?;
        let follower = Follower::start(
            &unit,
            FollowFrom::After(cursor.as_deref()),
            namespace,
            write,
        )?;
        (Some(read), Some(follower))
    } else {
        (None, None)
    };
    let mut watch = UnitWatch::new(sd, &unit).await?;
    crate::api::machines::start(ctx, &request.start, report).await?;
    if let Some(task) = handover.0.as_mut() {
        let handed = tokio::time::timeout(Duration::from_secs(10), task).await;
        if !matches!(handed, Ok(Ok(Ok(())))) {
            let reason = match handed {
                Ok(Ok(Err(e))) => format!("{e:#}"),
                _ => "it did not ask for them".to_string(),
            };
            let stop = crate::api::machines::StopRequest {
                name: name.clone(),
                force: true,
                wait: true,
                timeout: Some(0),
                signal: None,
            };
            let _ = crate::api::machines::stop(ctx, &stop, report).await;
            bail!("{name} did not get its terminal or input ({reason}); was its unit changed by hand?");
        }
    }
    let started = sd.exec_main_start_usec(&unit).await.unwrap_or(0);
    let main_pid = watch.saw(sd.exec_main_pid(&unit).await.unwrap_or(0), started);
    // As the start left it, with the flags of this run applied.
    let pid1 = ctx
        .store
        .load_image(&name)?
        .is_some_and(|r| r.program_is_pid1());
    Ok(Attached {
        name,
        app,
        pid1,
        terminal,
        keep,
        output,
        follower,
        drain,
        watch,
        main_pid,
    })
}

impl Attached {
    /// Waits for the end and gives the exit code. If the caller goes first, a machine with
    /// a terminal is stopped (nothing would read it); any other one goes on alone.
    pub async fn finish(
        mut self,
        ctx: Arc<crate::api::Context>,
        caller_gone: impl std::future::Future<Output = ()>,
        sent: Arc<Mutex<Option<i32>>>,
    ) -> i32 {
        let ending = tokio::select! {
            ending = self.watch.ended() => ending,
            _ = caller_gone => {
                if let Some(drain) = self.drain.take() {
                    // The machine goes on alone, and what it writes is read and dropped
                    // until it ends: by a unit of its own, as a reader in the service
                    // would end with a restart of the service, and the program with it at
                    // its next write. Here only when systemd takes no such unit.
                    blocking(&drain);
                    let outside = match ctx.sd().await {
                        Ok(sd) => drain_outside(sd, &self.name, drain).await,
                        Err(_) => Err(drain),
                    };
                    if let Err(drain) = outside {
                        std::thread::spawn(move || {
                            let mut file = std::fs::File::from(drain);
                            let mut buf = [0u8; 4096];
                            while matches!(std::io::Read::read(&mut file, &mut buf), Ok(n) if n > 0) {}
                        });
                    }
                    let _ = self.watch.ended().await;
                    return 0;
                }
                let Some(keep) = self.keep.take() else {
                    if let Some(follower) = self.follower.take() {
                        follower.finish().await;
                    }
                    return 0;
                };
                // What the machine still writes is read and dropped, or it would block.
                blocking(&keep);
                std::thread::spawn(move || {
                    let mut file = std::fs::File::from(keep);
                    let mut buf = [0u8; 4096];
                    while matches!(std::io::Read::read(&mut file, &mut buf), Ok(n) if n > 0) {}
                });
                let stop = crate::api::machines::StopRequest {
                    name: self.name.clone(),
                    force: false,
                    wait: true,
                    timeout: None,
                    signal: None,
                };
                let _ = crate::api::machines::stop(&ctx, &stop, &|_| {}).await;
                self.watch.ended().await
            }
        };
        // Read now: run --rm removes the machine, and its last-signal mark, right after.
        let sent = sent
            .lock()
            .unwrap()
            .or_else(|| ctx.store.last_signal(&self.name));
        if let Some(follower) = self.follower.take() {
            follower.finish().await;
        }
        // The code is the caller's once the machine is down: what looks at it then sees
        // it ended.
        if ending.is_ok() {
            if let Ok(sd) = ctx.sd().await {
                self.watch.down(sd).await;
            }
        }
        match ending {
            Ok(ending) => exit_code(&ending, sent, self.app && !self.pid1),
            Err(_) => 125,
        }
    }
}

/// Clears O_NONBLOCK on a descriptor whose client is gone. The client read its copy
/// without blocking, and the flag belongs to the open file description the copies
/// share: a reader that drops the output would stop at the first empty read, and the
/// program die or block at its next write.
fn blocking(fd: &OwnedFd) {
    use nix::fcntl::{fcntl, FcntlArg, OFlag};
    if let Ok(flags) = fcntl(fd, FcntlArg::F_GETFL) {
        let flags = OFlag::from_bits_truncate(flags) - OFlag::O_NONBLOCK;
        let _ = fcntl(fd, FcntlArg::F_SETFL(flags));
    }
}

/// Hands the read end of a machine's output that nobody reads any more to a transient
/// unit that reads and drops it until the machine ends; gives it back when systemd
/// takes no such unit.
async fn drain_outside(sd: &Systemd, name: &str, drain: OwnedFd) -> Result<(), OwnedFd> {
    let Ok(copy) = drain.try_clone() else {
        return Err(drain);
    };
    let Ok(properties) = drain_unit(name, copy) else {
        return Err(drain);
    };
    let unit = format!("nspawn-drain-{name}.service");
    match sd.start_transient(&unit, properties, "fail").await {
        Ok(()) => Ok(()),
        Err(_) => Err(drain),
    }
}

/// The unit of `drain_outside`: cat from the pipe to nowhere, gone once the pipe ends.
fn drain_unit(name: &str, read: OwnedFd) -> Result<Vec<(String, OwnedValue)>> {
    let mut properties = transient_service(
        &format!("Output of nspawn machine {name}, read and dropped"),
        &["/usr/bin/cat".to_string()],
    );
    let stdin = OwnedValue::try_from(zbus::zvariant::Fd::from(read))
        .context("passing the output's pipe")?;
    properties.push(("StandardInputFileDescriptor".into(), stdin));
    for stream in ["StandardOutput", "StandardError"] {
        let null = OwnedValue::try_from(zbus::zvariant::Value::from("null"))
            .expect("plain values carry no file descriptor");
        properties.push((stream.into(), null));
    }
    Ok(properties)
}

/// Properties of a transient unit that runs `argv` once and goes away when done.
pub fn transient_service(description: &str, argv: &[String]) -> Vec<(String, OwnedValue)> {
    let value = |v: zbus::zvariant::Value<'_>| {
        OwnedValue::try_from(v).expect("plain values carry no file descriptor")
    };
    vec![
        ("Description".into(), value(description.into())),
        (
            "ExecStart".into(),
            value(vec![(argv[0].clone(), argv.to_vec(), false)].into()),
        ),
        ("CollectMode".into(), value("inactive-or-failed".into())),
    ]
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_pipe_its_client_read_without_blocking_is_drained_to_its_end() {
        use std::io::{Read, Write};
        let (read, write) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).unwrap();
        let drain = read.try_clone().unwrap();
        use nix::fcntl::{fcntl, FcntlArg, OFlag};
        let flags = OFlag::from_bits_truncate(fcntl(&read, FcntlArg::F_GETFL).unwrap());
        fcntl(&read, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).unwrap();
        drop(read);
        super::blocking(&drain);
        let mut write = std::fs::File::from(write);
        let reader = std::thread::spawn(move || {
            let mut file = std::fs::File::from(drain);
            let mut all = Vec::new();
            file.read_to_end(&mut all).map(|_| all)
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        write.write_all(b"later").unwrap();
        drop(write);
        assert_eq!(reader.join().unwrap().unwrap(), b"later");
    }

    use super::*;

    #[tokio::test]
    async fn a_hand_over_goes_with_the_run_that_failed() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let guard = AbortOnDrop(Some(tokio::spawn(async move {
            // Holds what a hand-over holds until it is ended.
            let _held = tx;
            std::future::pending::<()>().await
        })));
        drop(guard);
        assert!(rx.await.is_err(), "the task and what it held are gone");
    }

    fn service(pid: u32, started: u64, code: i32, status: i32) -> Changed<'static> {
        use zbus::zvariant::Value;
        HashMap::from([
            ("ExecMainPID", Value::from(pid)),
            ("ExecMainStartTimestampMonotonic", Value::from(started)),
            ("ExecMainCode", Value::from(code)),
            ("ExecMainStatus", Value::from(status)),
        ])
    }

    #[test]
    fn the_output_left_behind_is_read_by_a_unit_of_its_own() {
        let (read, _write) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).unwrap();
        let properties = drain_unit("web", read).unwrap();
        let get = |key: &str| {
            properties
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.to_string())
                .unwrap_or_default()
        };
        assert!(get("ExecStart").contains("/usr/bin/cat"));
        assert!(properties
            .iter()
            .any(|(k, v)| k == "StandardInputFileDescriptor"
                && matches!(&**v, zbus::zvariant::Value::Fd(_))));
        assert_eq!(get("StandardOutput"), "\"null\"");
        assert_eq!(get("StandardError"), "\"null\"");
        assert_eq!(get("CollectMode"), "\"inactive-or-failed\"");
    }

    #[test]
    fn the_ending_of_the_run_before_is_not_this_run_s() {
        // The run before exited 3 at 1000 and left its unit failed; the start of this one
        // announces that ending once more before its own process starts.
        let mut main = MainProcess {
            earlier: 1000,
            ..MainProcess::default()
        };
        assert!(main
            .service_changed(&service(41, 1000, CLD_EXITED, 3))
            .is_none());
        assert_eq!(
            main.saw(41, 1000),
            0,
            "the earlier run's PID is not this one's"
        );
        assert!(main.service_changed(&service(57, 2000, 0, 0)).is_none());
        assert_eq!(main.saw(57, 2000), 57);
        let end = main
            .service_changed(&service(57, 2000, CLD_EXITED, 0))
            .unwrap();
        assert_eq!((end.code, end.status), (CLD_EXITED, 0));

        // A unit that never ran, or ran with nothing left: the first ending is the run's.
        let mut main = MainProcess::default();
        assert!(main.service_changed(&service(9, 500, 0, 0)).is_none());
        let end = main
            .service_changed(&service(9, 500, CLD_EXITED, 3))
            .unwrap();
        assert_eq!(end.status, 3);

        // A reboot the unit restarts goes on to the next run.
        let mut main = MainProcess::default();
        assert!(main
            .service_changed(&service(9, 500, CLD_EXITED, REBOOT))
            .is_none());
        assert!(main.service_changed(&service(12, 600, 0, 0)).is_none());
        let end = main
            .service_changed(&service(12, 600, CLD_EXITED, 0))
            .unwrap();
        assert_eq!(end.status, 0);
    }

    #[test]
    fn a_reboot_ends_the_run_when_the_unit_stops_not_on_its_way_to_the_restart() {
        let unit = |active: &str, sub: &str| {
            HashMap::from([
                (
                    "ActiveState",
                    zbus::zvariant::Value::from(active.to_string()),
                ),
                ("SubState", zbus::zvariant::Value::from(sub.to_string())),
            ])
        };
        let mut main = MainProcess::default();
        assert!(main.service_changed(&service(9, 500, 0, 0)).is_none());
        assert!(main
            .service_changed(&service(9, 500, CLD_EXITED, REBOOT))
            .is_none());
        // systemd 254 and later pass through an inactive state before the restart.
        assert!(main
            .unit_changed(&unit("inactive", "dead-before-auto-restart"))
            .is_none());
        assert!(main
            .unit_changed(&unit("failed", "failed-before-auto-restart"))
            .is_none());
        assert!(main
            .unit_changed(&unit("activating", "auto-restart"))
            .is_none());
        let end = main.unit_changed(&unit("inactive", "dead")).unwrap();
        assert_eq!((end.code, end.status), (CLD_EXITED, REBOOT));
        assert!(unit_stopped(Some("failed"), None));
        assert!(!unit_stopped(Some("active"), Some("running")));
    }

    fn ending(code: i32, status: i32, result: &str) -> Ending {
        Ending {
            code,
            status,
            result: result.into(),
        }
    }

    #[test]
    fn exit_codes_follow_the_program_or_its_signal() {
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 3, "exit-code"), None, true),
            3
        );
        assert_eq!(exit_code(&ending(CLD_EXITED, 0, "success"), None, true), 0);
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 255, "exit-code"), Some(2), true),
            130,
            "Ctrl-C forwarded to the program"
        );
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 255, "exit-code"), None, true),
            255,
            "a signal nobody here sent stays unknown"
        );
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 255, "exit-code"), Some(15), false),
            255,
            "a booted machine's 255 is its own"
        );
        assert_eq!(exit_code(&ending(CLD_KILLED, 9, "signal"), None, true), 137);
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 1, "exit-code"), Some(9), true),
            137,
            "kill of the whole machine on systemd 259 and newer"
        );
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 1, "exit-code"), Some(15), true),
            1
        );
        assert_eq!(
            exit_code(&ending(CLD_DUMPED, 11, "core-dump"), None, true),
            139
        );
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 1, "oom-kill"), None, true),
            137
        );
        // A program that is PID 1 can legitimately exit with 255, and a SIGKILL ends
        // systemd-nspawn with 1.
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 255, "exit-code"), Some(15), false),
            255
        );
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 1, "exit-code"), Some(9), false),
            137
        );
        assert_eq!(
            exit_code(&ending(CLD_EXITED, 1, "exit-code"), Some(15), false),
            1
        );
    }

    #[test]
    fn messages_are_read_back_as_they_were_written() {
        let text: Value = serde_json::json!({"MESSAGE": "hello\r", "_COMM": "systemd-nspawn"});
        assert_eq!(message_bytes(&text).unwrap(), b"hello");
        // The terminal adds one CR: the program's own stays, and so does one before a
        // break that is no newline of the terminal's.
        let own = serde_json::json!({"MESSAGE": [104, 13, 13], "_COMM": "systemd-nspawn"});
        assert_eq!(message_bytes(&own).unwrap(), b"h\r");
        let cut = serde_json::json!({"MESSAGE": [104, 13], "_COMM": "systemd-nspawn", "_LINE_BREAK": "line-max"});
        assert_eq!(message_bytes(&cut).unwrap(), b"h\r");
        assert!(from_machine(&text));
        assert!(from_machine(
            &serde_json::json!({"MESSAGE": "4", "_COMM": "wc"})
        ));
        assert!(!from_machine(
            &serde_json::json!({"MESSAGE": "note", "_COMM": "nspawn"})
        ));
        let relayed = crate::attach::RELAY_NAME.to_str().unwrap();
        let relayed = serde_json::json!({"MESSAGE": [104, 13], "_COMM": relayed});
        assert!(from_machine(&relayed));
        assert_eq!(message_bytes(&relayed).unwrap(), b"h\r");
        let colours: Value = serde_json::json!({
            "MESSAGE": [27, 91, 51, 49, 109, 104, 105, 13],
            "_COMM": "systemd-nspawn"
        });
        assert_eq!(message_bytes(&colours).unwrap(), b"\x1b[31mhi");
        // Written by the program itself: its CR is its own.
        let piped: Value = serde_json::json!({"MESSAGE": [104, 105, 13], "_COMM": "cat"});
        assert_eq!(message_bytes(&piped).unwrap(), b"hi\r");
        assert_eq!(line_end(&piped), b"\n");
        for (reason, end) in [
            ("nul", &b"\0"[..]),
            ("line-max", b""),
            ("eof", b""),
            ("pid-change", b""),
        ] {
            let entry = serde_json::json!({"MESSAGE": "x", "_LINE_BREAK": reason});
            assert_eq!(line_end(&entry), end, "{reason}");
        }
        assert_eq!(message_bytes(&serde_json::json!({"MESSAGE": [300]})), None);
        assert_eq!(message_bytes(&serde_json::json!({})), None);
    }

    #[test]
    fn the_follower_reads_the_unit_after_the_cursor_or_since_a_time() {
        let after = FollowFrom::After(Some("s=1;i=2"));
        let argv = follower_arguments("systemd-nspawn@web.service", after, None);
        assert!(argv.contains(&"--after-cursor=s=1;i=2".to_string()));
        assert!(argv.contains(&"_SYSTEMD_UNIT=systemd-nspawn@web.service".to_string()));
        assert!(argv.contains(&"--follow".to_string()));
        let end = FollowFrom::After(None);
        assert!(follower_arguments("u", end, None).contains(&"--lines=0".to_string()));
        assert!(follower_arguments("u", end, Some("nspawn"))
            .contains(&"--namespace=nspawn".to_string()));
        let since = follower_arguments("u", FollowFrom::Since(1_700_000_000_000_042), None);
        assert!(
            since.contains(&"--since=@1700000000.000042".to_string()),
            "{since:?}"
        );
        assert!(!since.iter().any(|a| a == "--lines=0"), "{since:?}");
    }
}
