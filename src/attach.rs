//! A terminal, an input or an output for an app's program (run -t, -i, and a run of a
//! machine whose log driver is none). systemd-nspawn takes its
//! console mode only on its command line, and the unit's stdio is fixed in its files, so
//! an app machine's ExecStart is `nspawn attach-exec NAME -- ARGV`: when a run waits on
//! the service's socket for that machine, it receives the descriptors there and execs
//! ARGV on them with the matching --console; otherwise it execs ARGV, with --console=pipe
//! for a program that asked for no terminal (`--no-tty`), whose input is the unit's empty
//! one unless it stays open (`--open-stdin`), or as it is. Nothing of a run is written to
//! the unit, so no later start can pick up a stale terminal.
//!
//! A program that writes into systemd-nspawn's output itself gets a pipe, which
//! `nspawn attach-relay` copies into the journal's stream: a socket cannot be opened again
//! through /dev/stdout or /dev/stderr (ENXIO), where programs that log into files of those
//! names open them.

use std::convert::Infallible;
use std::ffi::OsString;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::nsenter;

/// One socket per waiting run.
pub const DIR: &str = "/run/nspawn/attach";

pub fn socket_path(name: &str) -> PathBuf {
    PathBuf::from(DIR).join(format!("{name}.sock"))
}

/// What a run hands over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// A pseudo terminal for stdin and stdout, and its TERM.
    Tty { term: String },
    /// The caller's stdin; the output stays in the journal.
    Stdin,
    /// A pipe for stdout and stderr, and the caller's stdin when `stdin`: the output of a
    /// machine that keeps none in the journal.
    Output { stdin: bool },
}

impl Mode {
    fn encode(&self) -> Vec<u8> {
        match self {
            Mode::Tty { term } => format!("tty\n{term}\n").into_bytes(),
            Mode::Stdin => b"stdin\n".to_vec(),
            Mode::Output { stdin: false } => b"output\n".to_vec(),
            Mode::Output { stdin: true } => b"output\nstdin\n".to_vec(),
        }
    }

    /// How many descriptors come with the mode.
    fn descriptors(&self) -> usize {
        match self {
            Mode::Output { stdin: true } => 2,
            _ => 1,
        }
    }

    fn decode(bytes: &[u8]) -> Option<Mode> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines();
        match lines.next()? {
            "tty" => Some(Mode::Tty {
                term: lines.next().filter(|t| !t.is_empty())?.to_string(),
            }),
            "stdin" => Some(Mode::Stdin),
            "output" => match lines.next() {
                None => Some(Mode::Output { stdin: false }),
                Some("stdin") => Some(Mode::Output { stdin: true }),
                Some(_) => None,
            },
            _ => None,
        }
    }

    fn console(&self) -> &'static str {
        match self {
            Mode::Tty { .. } => "--console=interactive",
            Mode::Stdin | Mode::Output { .. } => "--console=pipe",
        }
    }
}

/// The ExecStart of a machine. With `journal`, the output systemd-nspawn relays goes to
/// that journald namespace instead of the unit's own stdout, unless a run takes it. With
/// `no_tty`, a program no run hands a terminal or an input writes into systemd-nspawn's
/// output and error itself instead of a terminal of its own, and reads the unit's empty
/// input, or with `open_stdin` one that holds nothing and never ends.
pub fn exec(
    name: &str,
    journal: Option<&str>,
    (no_tty, open_stdin): (bool, bool),
    argv: &[OsString],
) -> Result<Infallible> {
    let Some((program, rest)) = argv.split_first() else {
        bail!("attach-exec: nothing to run");
    };
    let mut command = std::process::Command::new(program);
    let mut taken = false;
    let mut piped = false;
    let handed = receive(name).unwrap_or_else(|e| {
        // The run notices that nothing arrived; the machine starts anyway.
        eprintln!("attach-exec: {e:#}");
        None
    });
    match handed {
        Some((mode, fds, mut stream)) => {
            taken = !matches!(mode, Mode::Stdin);
            piped = matches!(mode, Mode::Stdin);
            let fd = &fds[0];
            match &mode {
                Mode::Tty { term } => {
                    nix::unistd::dup2_stdin(fd).context("attaching standard input")?;
                    nix::unistd::dup2_stdout(fd).context("attaching standard output")?;
                    // As the controlling terminal of the session systemd made, resizes
                    // reach systemd-nspawn as SIGWINCH.
                    let _ = nix::unistd::setsid();
                    if let Err(e) = nsenter::take_controlling_terminal(fd) {
                        eprintln!("attach-exec: the terminal cannot be the controlling one: {e}");
                    }
                    command.env("TERM", term);
                }
                Mode::Stdin => {
                    nix::unistd::dup2_stdin(fd).context("attaching standard input")?;
                }
                Mode::Output { stdin } => {
                    nix::unistd::dup2_stdout(fd).context("attaching standard output")?;
                    nix::unistd::dup2_stderr(fd).context("attaching standard error")?;
                    if *stdin {
                        nix::unistd::dup2_stdin(&fds[1]).context("attaching standard input")?;
                    }
                    keep_own_messages_in_journal(&mut command);
                }
            }
            command.arg(mode.console());
            stream.write_all(b"ok").context("answering the run")?;
        }
        None if no_tty => {
            piped = true;
            if open_stdin {
                match endless_input() {
                    Ok(input) => {
                        nix::unistd::dup2_stdin(&input).context("attaching standard input")?
                    }
                    Err(e) => eprintln!("attach-exec: {e:#}; the program's input is empty"),
                }
            }
            command.arg("--console=pipe");
        }
        None => {}
    }
    // A terminal or a pipe of a run carries the output itself.
    if let (Some(namespace), false) = (journal, taken) {
        match journal_stream(namespace, name) {
            Ok(stream) => {
                nix::unistd::dup2_stdout(&stream).context("attaching the journal")?;
            }
            // Better the system's journal than no machine.
            Err(e) => eprintln!("attach-exec: {e:#}; the output goes to the system's journal"),
        }
    }
    // With --console=pipe the program writes to systemd-nspawn's stderr too, which goes
    // where its output goes: the unit's stderr is the system's journal with --log-driver
    // local, and the journal again with none, whose output is dropped.
    if piped {
        if is_socket(std::io::stdout()) {
            if let Err(e) = relay_output() {
                eprintln!("attach-exec: {e:#}; the program writes into the journal's socket");
            }
        }
        nix::unistd::dup2_stderr(std::io::stdout()).context("attaching standard error")?;
        keep_own_messages_in_journal(&mut command);
    }
    let error = command.args(rest).exec();
    bail!("running {}: {error}", program.to_string_lossy())
}

fn is_socket(fd: impl AsFd) -> bool {
    nix::sys::stat::fstat(fd).is_ok_and(|st| {
        nix::sys::stat::SFlag::from_bits_truncate(st.st_mode) & nix::sys::stat::SFlag::S_IFMT
            == nix::sys::stat::SFlag::S_IFSOCK
    })
}

/// Makes standard output a pipe whose other end `nspawn attach-relay` copies into what
/// standard output was. The relay stays in the unit's cgroup, which the unit waits to be
/// empty (ExitType=cgroup), so that it writes the last lines after the machine is gone.
fn relay_output() -> Result<()> {
    let (read, write) =
        nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).context("creating the output's pipe")?;
    let sink = std::io::stdout()
        .as_fd()
        .try_clone_to_owned()
        .context("taking the output's stream")?;
    // The path of the binary, unless a newer package replaced it: then the one running.
    let exe = std::env::current_exe()
        .ok()
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("/proc/self/exe"));
    std::process::Command::new(exe)
        .arg("attach-relay")
        .stdin(std::process::Stdio::from(read))
        .stdout(std::process::Stdio::from(sink))
        .spawn()
        .context("starting nspawn attach-relay")?;
    nix::unistd::dup2_stdout(&write).context("attaching standard output")?;
    Ok(())
}

/// `nspawn attach-relay`: its input, the pipe of a program's output, into its output until
/// every writer is gone. A stream that fails is not the program's concern: the rest is
/// read and dropped, so that the program neither blocks nor gets SIGPIPE.
pub fn relay() -> ! {
    // The journal files the lines under the writer's name, which readers tell from the
    // hooks' (nspawn).
    let _ = nix::sys::prctl::set_name(RELAY_NAME);
    copy_to_the_end(std::io::stdin(), std::io::stdout());
    std::process::exit(0)
}

/// The relay's process name, the `_COMM` of the lines it writes.
pub const RELAY_NAME: &std::ffi::CStr = c"nspawn-relay";

fn copy_to_the_end(from: impl AsFd, to: impl AsFd) {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut writing = true;
    loop {
        let n = match nix::unistd::read(&from, &mut buffer) {
            Ok(0) => return,
            Ok(n) => n,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(e) => {
                eprintln!("attach-relay: reading the program's output: {e}");
                return;
            }
        };
        if writing {
            if let Err(e) = write_all(&to, &buffer[..n]) {
                eprintln!("attach-relay: writing the program's output: {e}; the rest is dropped");
                writing = false;
            }
        }
    }
}

fn write_all(to: impl AsFd, mut bytes: &[u8]) -> nix::Result<()> {
    while !bytes.is_empty() {
        match nix::unistd::write(&to, bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(nix::errno::Errno::EINTR) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The input of a program made with one that stays open (OpenStdin), which nothing writes
/// to: a pipe opened again for reading and writing, so that the program holds a writer as
/// long as it holds its input and never reads its end.
fn endless_input() -> Result<OwnedFd> {
    let (read, _write) =
        nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).context("creating the program's input")?;
    let path = format!("/proc/self/fd/{}", read.as_raw_fd());
    nix::fcntl::open(
        path.as_str(),
        nix::fcntl::OFlag::O_RDWR | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .with_context(|| format!("opening {path} for reading and writing"))
}

/// systemd-nspawn logs to its stderr unless that is the unit's journal stream: once its
/// stderr is the program's output, its own messages (a notice on every start since 262)
/// would land among the program's lines. They go to the system's journal instead. The
/// machine's environment is systemd-nspawn's to build, so this stays outside.
fn keep_own_messages_in_journal(command: &mut std::process::Command) {
    command.env("SYSTEMD_LOG_TARGET", "journal");
}

/// A stream into journald's `namespace`, as sd_journal_stream_fd_with_namespace() opens
/// it: the header names the identifier, the machine's unit, priority info, no level
/// prefix (a line that starts with <N> keeps it, as the unit drop-in has it for a
/// machine on the journal driver), and nothing forwarded. journald files a line under
/// the unit of the process that wrote it; with --console=pipe that is the program, and
/// when it is gone by then (a short `wc -c`) the unit named here, which journald takes
/// from root, is what the line gets.
fn journal_stream(namespace: &str, identifier: &str) -> Result<OwnedFd> {
    let path = journal_stream_path(namespace);
    let stream =
        UnixStream::connect(&path).with_context(|| format!("connecting to {}", path.display()))?;
    stream
        .shutdown(std::net::Shutdown::Read)
        .context("closing the journal stream's reading side")?;
    (&stream)
        .write_all(journal_stream_header(identifier, &machine_unit(identifier)).as_bytes())
        .with_context(|| format!("writing to {}", path.display()))?;
    Ok(stream.into())
}

fn journal_stream_path(namespace: &str) -> PathBuf {
    PathBuf::from(format!("/run/systemd/journal.{namespace}/stdout"))
}

fn journal_stream_header(identifier: &str, unit: &str) -> String {
    format!("{identifier}\n{unit}\n6\n0\n0\n0\n0\n")
}

fn machine_unit(name: &str) -> String {
    format!("systemd-nspawn@{name}.service")
}

fn receive(name: &str) -> Result<Option<(Mode, Vec<OwnedFd>, UnixStream)>> {
    let path = socket_path(name);
    if !path.exists() {
        return Ok(None);
    }
    // A socket left by a service that went away refuses the connection.
    let Ok(stream) = UnixStream::connect(&path) else {
        return Ok(None);
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .context("setting a timeout on the run's socket")?;
    let (bytes, fds) = nsenter::receive_fds(&stream)?;
    let mode = Mode::decode(&bytes).context("the run sent something unexpected")?;
    if fds.len() != mode.descriptors() {
        bail!(
            "the run sent {} descriptors instead of {}",
            fds.len(),
            mode.descriptors()
        );
    }
    Ok(Some((mode, fds, stream)))
}

/// The service's end of one run's socket, removed when dropped.
pub struct Listener {
    name: String,
    path: PathBuf,
    /// The inode bound, so that only this socket is removed: another run of the same
    /// name may have replaced it meanwhile.
    ino: u64,
    listener: tokio::net::UnixListener,
}

impl Listener {
    /// Binds the run's socket. One a run still waits on is left alone and refused; one
    /// left behind by a run that went (nothing answers) is replaced.
    pub fn bind(name: &str) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let dir = PathBuf::from(DIR);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restricting {}", dir.display()))?;
        let path = socket_path(name);
        let listener = match tokio::net::UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if UnixStream::connect(&path).is_ok() {
                    bail!("a run of {name} is waiting to hand its terminal or input over already");
                }
                std::fs::remove_file(&path)
                    .with_context(|| format!("removing {}", path.display()))?;
                tokio::net::UnixListener::bind(&path)
                    .with_context(|| format!("listening on {}", path.display()))?
            }
            Err(e) => return Err(e).with_context(|| format!("listening on {}", path.display())),
        };
        let ino = std::fs::symlink_metadata(&path)
            .with_context(|| format!("looking at {}", path.display()))?
            .ino();
        Ok(Listener {
            name: name.to_string(),
            path,
            ino,
            listener,
        })
    }

    /// Hands `fds` over when the machine's ExecStart asks, and waits for it to take them.
    /// Only a root process in the machine's own unit is answered.
    pub async fn hand_over(&self, mode: &Mode, fds: &[OwnedFd], timeout: Duration) -> Result<()> {
        if fds.len() != mode.descriptors() {
            bail!(
                "{} descriptors for a mode that takes {}",
                fds.len(),
                mode.descriptors()
            );
        }
        let fds: Vec<&OwnedFd> = fds.iter().collect();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let (mut stream, _) = tokio::time::timeout_at(deadline, self.listener.accept())
                .await
                .with_context(|| format!("{} did not ask for its terminal or input", self.name))?
                .context("accepting on the run's socket")?;
            let Ok(credentials) = stream.peer_cred() else {
                continue;
            };
            let in_unit = credentials
                .pid()
                .and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok())
                .is_some_and(|cgroup| in_machine_unit(&cgroup, &self.name));
            if credentials.uid() != 0 || !in_unit {
                continue;
            }
            nsenter::send_fds(&stream, &mode.encode(), &fds)?;
            let mut answer = [0u8; 2];
            use tokio::io::AsyncReadExt;
            tokio::time::timeout_at(deadline, stream.read_exact(&mut answer))
                .await
                .with_context(|| format!("{} did not take its terminal or input", self.name))?
                .context("reading the machine's answer")?;
            if &answer != b"ok" {
                bail!("{} refused its terminal or input", self.name);
            }
            return Ok(());
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if std::fs::symlink_metadata(&self.path)
            .map(|m| m.ino() == self.ino)
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether a /proc/PID/cgroup is the unit of machine `name` or below it.
fn in_machine_unit(cgroup: &str, name: &str) -> bool {
    let unit = format!("/systemd-nspawn@{name}.service");
    cgroup.lines().any(|line| {
        line.strip_prefix("0::").is_some_and(|path| {
            path.split_once(&unit)
                .is_some_and(|(_, rest)| rest.is_empty() || rest.starts_with('/'))
        })
    })
}

/// Removes the sockets a previous service left.
pub fn sweep() {
    if let Ok(entries) = std::fs::read_dir(DIR) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn the_relay_copies_everything_and_drains_a_stream_that_failed() {
        let (from, into) = nix::unistd::pipe().unwrap();
        let (out, sink) = nix::unistd::pipe().unwrap();
        let lines: String = (0..5000).map(|i| format!("line-{i}\n")).collect();
        let writer = {
            let lines = lines.clone();
            std::thread::spawn(move || write_all(&into, lines.as_bytes()).unwrap())
        };
        let reader = std::thread::spawn(move || {
            let mut got = Vec::new();
            std::fs::File::from(out).read_to_end(&mut got).unwrap();
            got
        });
        copy_to_the_end(&from, &sink);
        drop(sink);
        writer.join().unwrap();
        assert_eq!(String::from_utf8(reader.join().unwrap()).unwrap(), lines);
        // Its stream gone, it still reads to the end, and the program's writes succeed.
        let (from, into) = nix::unistd::pipe().unwrap();
        let (out, sink) = nix::unistd::pipe().unwrap();
        drop(out);
        let writer = std::thread::spawn(move || write_all(&into, &vec![b'x'; 1 << 20]).is_ok());
        copy_to_the_end(&from, &sink);
        assert!(writer.join().unwrap());
    }

    #[test]
    fn a_journal_s_socket_is_told_from_a_pipe() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(is_socket(&a));
        let (read, _write) = nix::unistd::pipe().unwrap();
        assert!(!is_socket(&read));
    }

    #[test]
    fn the_program_s_endless_input_holds_nothing_and_never_ends() {
        let input = endless_input().unwrap();
        nix::fcntl::fcntl(
            &input,
            nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        )
        .unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(
            nix::unistd::read(&input, &mut byte),
            Err(nix::errno::Errno::EAGAIN),
            "nothing to read, and no end of file"
        );
    }

    #[test]
    fn modes_survive_the_socket() {
        for mode in [
            Mode::Tty {
                term: "xterm-256color".into(),
            },
            Mode::Stdin,
            Mode::Output { stdin: false },
            Mode::Output { stdin: true },
        ] {
            assert_eq!(Mode::decode(&mode.encode()), Some(mode));
        }
        assert_eq!(Mode::Output { stdin: true }.descriptors(), 2);
        assert_eq!(Mode::Output { stdin: false }.descriptors(), 1);
        assert_eq!(Mode::decode(b"output\nstderr\n"), None);
        assert_eq!(Mode::decode(b"tty\n\n"), None, "a terminal needs its TERM");
        assert_eq!(Mode::decode(b"shell\n"), None);
    }

    #[test]
    fn the_journal_stream_is_opened_as_systemd_does() {
        assert_eq!(
            journal_stream_path("nspawn"),
            PathBuf::from("/run/systemd/journal.nspawn/stdout")
        );
        // Identifier, unit, priority 6, no level prefix, no syslog, kmsg or console.
        assert_eq!(
            journal_stream_header("web", &machine_unit("web")),
            "web\nsystemd-nspawn@web.service\n6\n0\n0\n0\n0\n"
        );
    }

    #[test]
    fn only_the_machine_s_own_unit_is_answered() {
        let own = "0::/machine.slice/systemd-nspawn@web.service/supervisor\n";
        assert!(in_machine_unit(own, "web"));
        assert!(in_machine_unit(
            "0::/machine.slice/systemd-nspawn@web.service\n",
            "web"
        ));
        assert!(!in_machine_unit(own, "we"));
        assert!(!in_machine_unit(
            "0::/machine.slice/systemd-nspawn@web.service2/x\n",
            "web"
        ));
        assert!(!in_machine_unit("0::/user.slice/user-1000.slice\n", "web"));
    }
}
