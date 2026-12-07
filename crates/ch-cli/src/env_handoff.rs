//! Keeping `ch`'s own environment, API keys included, out of `ps` on macOS.
//!
//! macOS lets any process of the same user read another's starting environment, the
//! one it was exec'd with: `ps -wwE -p <pid>` shows it. Changing the environment with
//! `setenv` or `unsetenv` afterwards doesn't change what `ps` shows. So `ch` starts by
//! moving its environment: it writes every variable into a socket and execs itself
//! again, as the same process, with only `CH_ENV_FD` (the socket's descriptor number)
//! and the variables that act at exec (`DYLD_*`, `Malloc*`) in its environment. The
//! new image reads the variables back and sets them before anything else runs. `ch`,
//! and the commands it starts, see the same environment as before, and `ps` shows only
//! what the exec kept.
//!
//! A socket pair rather than a pipe because nothing reads until after the exec, and a
//! pipe holds only 64 KiB. Its buffers are raised to hold more than macOS lets an
//! environment be (1 MiB with the arguments).
//!
//! Limits:
//! - Until the exec, `ps` still shows everything: a few milliseconds, which a process
//!   of the same user polling `ps` can catch. That ends before `ch` runs any command.
//! - Only `ch`'s own entry is covered. Programs it starts with a secret in their
//!   environment (an MCP server's token) show it in theirs.
//! - Anything that can read `ch`'s memory (a debugger, root) still sees the keys.
//!
//! If the hand-off can't start, `ch` warns and runs with its environment where it was.
//! If the second image can't read it back, `ch` stops with an error: it has no
//! environment left to run with. On Linux `ch` makes itself non-dumpable instead (see
//! `main.rs`), which closes `/proc/<pid>/environ`.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

/// The variable that tells the second image where to read the environment from.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // only the tests use the rest elsewhere
const FD_VAR: &str = "CH_ENV_FD";

/// What the stream starts with, so a descriptor that isn't the hand-off is refused.
const HEADER: &[u8] = b"ch-env/1\0";

/// Variables that act when a program is exec'd, so the second image must get them at
/// its exec (`DYLD_INSERT_LIBRARIES`, `MallocStackLogging`). None is a secret.
fn acts_at_exec(key: &OsStr) -> bool {
    let key = key.as_bytes();
    key.starts_with(b"DYLD_") || key.starts_with(b"Malloc")
}

/// [`HEADER`], then `KEY=VALUE` entries, each ended by a NUL byte. Neither part can
/// hold a NUL.
fn encode(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<u8> {
    let mut out = HEADER.to_vec();
    for (key, value) in vars {
        out.extend_from_slice(key.as_bytes());
        out.push(b'=');
        out.extend_from_slice(value.as_bytes());
        out.push(0);
    }
    out
}

/// The entries [`encode`] wrote, or `None` without the header. A key is everything
/// before the first `=`. Entries with no usable key (empty, or no `=`) are dropped,
/// since they can't be set.
fn decode(bytes: &[u8]) -> Option<Vec<(OsString, OsString)>> {
    let body = bytes.strip_prefix(HEADER)?;
    let vars = body
        .split(|&b| b == 0)
        .filter_map(|entry| {
            let eq = entry.iter().position(|&b| b == b'=')?;
            let (key, value) = (&entry[..eq], &entry[eq + 1..]);
            (!key.is_empty()).then(|| {
                (
                    OsStr::from_bytes(key).to_os_string(),
                    OsString::from_vec(value.to_vec()),
                )
            })
        })
        .collect();
    Some(vars)
}

/// Moves the environment out of `ps`'s reach. `main` calls it first, before any
/// thread starts. Returns only in the second image, or when the hand-off couldn't
/// start (with a warning on stderr).
#[cfg(target_os = "macos")]
pub fn hide() {
    match std::env::var_os(FD_VAR) {
        Some(fd) => {
            if let Err(e) = imp::restore(&fd) {
                eprintln!("ch: error: couldn't read back the environment: {e:#}");
                std::process::exit(1);
            }
        }
        None => {
            let e = imp::reexec();
            eprintln!("ch: warning: couldn't hide the environment from other processes: {e:#}");
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::OsStr;
    use std::io::{Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
    use std::os::unix::fs::FileTypeExt as _;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt as _;
    use std::process::Command;

    use anyhow::{Context as _, anyhow, bail};
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use nix::sys::signal::{SigHandler, Signal, signal};
    use nix::sys::socket::{setsockopt, sockopt};

    use super::{FD_VAR, acts_at_exec, decode, encode};

    /// Socket buffer size: more than an environment can be (macOS caps arguments and
    /// environment together at 1 MiB).
    const BUFFER: usize = 2 << 20;

    /// Writes the environment into a socket and execs this program again with the
    /// socket's read end. Returns only on failure.
    pub(super) fn reexec() -> anyhow::Error {
        let Err(e) = try_reexec();
        e
    }

    fn try_reexec() -> anyhow::Result<std::convert::Infallible> {
        let exe = std::env::current_exe().context("finding ch's own path")?;
        let mut args = std::env::args_os();
        let arg0 = args.next().unwrap_or_else(|| exe.clone().into_os_string());
        let vars: Vec<_> = std::env::vars_os().collect();
        let bytes = encode(vars.iter().cloned());
        // Both ends are close-on-exec, so the write end closes at the exec and the
        // second image reads to the end without waiting.
        let (reader, mut writer) = UnixStream::pair().context("creating a socket pair")?;
        setsockopt(&writer, sockopt::SndBuf, &BUFFER)?;
        setsockopt(&reader, sockopt::RcvBuf, &BUFFER)?;
        // Nothing reads until the exec, so a full buffer would block for ever.
        writer.set_nonblocking(true)?;
        writer.write_all(&bytes).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                anyhow!(
                    "the environment ({} bytes) is larger than the socket holds",
                    bytes.len()
                )
            } else {
                anyhow!("writing to the socket: {e}")
            }
        })?;
        drop(writer);
        fcntl(&reader, FcntlArg::F_SETFD(FdFlag::empty()))?;
        let err = Command::new(&exe)
            .arg0(arg0)
            .args(args)
            .env_clear()
            .envs(vars.into_iter().filter(|(k, _)| acts_at_exec(k)))
            .env(FD_VAR, reader.as_raw_fd().to_string())
            .exec();
        ignore_sigpipe();
        Err(anyhow!("re-executing {}: {err}", exe.display()))
    }

    /// Undoes what a failed `exec` left behind. std's `exec` sets SIGPIPE back to its
    /// default just before it execs, and doesn't restore it when the exec fails. Rust
    /// programs ignore SIGPIPE, so a write to a closed pipe (an MCP server that exited)
    /// is an `EPIPE` error rather than the end of `ch`.
    #[allow(unsafe_code)]
    fn ignore_sigpipe() {
        // SAFETY: `SigIgn` installs no handler function, so no code of ours can run in
        // signal context; this only restores the disposition std set at startup.
        if let Err(e) = unsafe { signal(Signal::SIGPIPE, SigHandler::SigIgn) } {
            eprintln!("ch: warning: couldn't ignore SIGPIPE again: {e}");
        }
    }

    /// In the second image: reads the environment from the socket `fd` names and sets
    /// it.
    #[allow(unsafe_code)]
    pub(super) fn restore(fd: &OsStr) -> anyhow::Result<()> {
        // SAFETY (all three blocks): `main` calls this before it starts any thread, so
        // nothing reads the environment while it changes, which is what makes
        // `remove_var` and `set_var` sound. Ownership of the descriptor: before `main`
        // runs, nothing in this image has taken any descriptor it inherited, so taking
        // this one aliases nothing. Below, it is first checked to be open, above stderr
        // and a socket; whether it really is the hand-off is checked after the read, by
        // the header, and a stray one stops `ch` with an error.
        unsafe { std::env::remove_var(FD_VAR) };
        let n: RawFd = fd
            .to_str()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > 2)
            .with_context(|| format!("{FD_VAR} isn't a descriptor number"))?;
        let meta = std::fs::metadata(format!("/dev/fd/{n}"))
            .with_context(|| format!("{FD_VAR}={n} isn't open"))?;
        if !meta.file_type().is_socket() {
            bail!("{FD_VAR}={n} isn't ch's hand-off (not a socket)");
        }
        let mut socket = UnixStream::from(unsafe { OwnedFd::from_raw_fd(n) });
        // Everything was written before the exec, so a read that would wait means
        // this isn't the hand-off.
        socket.set_nonblocking(true)?;
        let mut bytes = Vec::new();
        socket
            .read_to_end(&mut bytes)
            .with_context(|| format!("reading {FD_VAR}={n}"))?;
        drop(socket);
        let vars = decode(&bytes)
            .with_context(|| format!("{FD_VAR}={n} isn't ch's hand-off (no header)"))?;
        for (key, value) in vars {
            unsafe { std::env::set_var(key, value) };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn decode_reads_back_what_encode_wrote() {
        let vars = vec![
            (os("PATH"), os("/usr/bin:/bin")),
            (os("EMPTY"), os("")),
            (os("EQUALS"), os("a=b==c")),
            (os("NEWLINE"), os("one\ntwo")),
            (
                OsString::from_vec(b"BYTES".to_vec()),
                OsString::from_vec(vec![0xff, 0xfe]),
            ),
        ];
        assert_eq!(decode(&encode(vars.clone())), Some(vars));
    }

    #[test]
    fn decode_drops_entries_it_could_not_set_and_needs_the_header() {
        let mut bytes = HEADER.to_vec();
        bytes.extend_from_slice(b"=nokey\0novalue\0\0A=1\0");
        assert_eq!(decode(&bytes), Some(vec![(os("A"), os("1"))]));
        assert_eq!(decode(b"A=1\0"), None);
    }

    #[test]
    fn only_variables_that_act_at_exec_are_kept_at_it() {
        for key in ["DYLD_INSERT_LIBRARIES", "MallocStackLogging"] {
            assert!(acts_at_exec(OsStr::new(key)), "{key}");
        }
        for key in ["ANTHROPIC_API_KEY", "PATH", "dyld_x"] {
            assert!(!acts_at_exec(OsStr::new(key)), "{key}");
        }
    }
}
