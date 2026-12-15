//! The Linux Landlock fence entrypoint, reached by re-executing the main
//! binary with the sandbox marker as its first argument.
//!
//! The host spawns the fence for every sandboxed command and every fence
//! probe. The fence applies a Landlock ruleset to itself, then replaces its
//! own image with the shell running the command: the rule set covers the
//! shell and its descendants, the host is never restricted, and exec
//! preserves the process group so the parent's group-kill semantics pass
//! through.
//!
//! The entrypoint runs before any runtime, logging, or terminal setup
//! exists, so the process it becomes is the fenced command, not a daemon.

#[cfg(debug_assertions)]
use std::env::var;
#[cfg(all(unix, not(test)))]
use std::os::unix::process::CommandExt;
#[cfg(all(unix, not(test)))]
use std::process::Command;
#[cfg(not(test))]
use std::process::exit;

/// The first argument that makes the main binary re-enter the fence
/// entrypoint instead of starting a session.
pub const SANDBOX_ENTRYPOINT: &str = "__sandbox-exec";

/// What the command line asked for.
#[derive(Debug, PartialEq, Eq)]
struct FenceInvocation {
    probe: bool,
    reads: Vec<String>,
    writes: Vec<String>,
    command: Option<String>,
}

/// Apply the fence to this process, then replace it with the command under
/// it. The host calls this from the first line of the main binary when the
/// sandbox marker is the first argument, before any other setup runs.
#[cfg(not(test))]
pub fn run_linux_sandbox_entrypoint<I: Iterator<Item = String>>(args: I) -> ! {
    let invocation = match parse_args(args) {
        Ok(invocation) => invocation,
        Err(message) => {
            eprintln!("sandbox fence: {message}");
            exit(2);
        }
    };
    run(invocation)
}

/// Parse the protocol: --probe, --read dir and --write dir flags, then --
/// followed by the shell command. Probe mode prints one status word to
/// stdout (enforced, enforced-partial, not-enforced, unavailable,
/// failed:reason) and exits. The grant set rides in argv, visible in the
/// process listing to the same user: directories the user authorized, not
/// secrets.
fn parse_args<I: Iterator<Item = String>>(mut args: I) -> Result<FenceInvocation, String> {
    let mut invocation = FenceInvocation {
        probe: false,
        reads: Vec::new(),
        writes: Vec::new(),
        command: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--probe" => invocation.probe = true,
            "--read" => {
                let dir = args.next().ok_or("--read needs a directory")?;
                invocation.reads.push(dir);
            }
            "--write" => {
                let dir = args.next().ok_or("--write needs a directory")?;
                invocation.writes.push(dir);
            }
            "--" => {
                invocation.command = args.next();
                break;
            }
            other => return Err(format!("unexpected argument: {other}")),
        }
    }
    if !invocation.probe && invocation.command.is_none() {
        return Err("no command after --".into());
    }
    Ok(invocation)
}

/// What the fence decided to do with one invocation, before the process
/// exits or execs. Split out of run so the decision is testable without a
/// process exit.
enum FenceAction {
    /// Probe mode: print this word and exit zero.
    Probe(String),
    /// Run mode: exec the command when may_exec is true, else exit one.
    Exec { may_exec: bool, command: String },
}

/// Apply the fence and decide what the process does next. Per-spawn resource
/// limits are deliberately absent: the rlimit primitives are per real user ID
/// (RLIMIT_NPROC counts every thread of the user, so a fenced shell on a
/// normal desktop fails its first fork) or per virtual address space
/// (RLIMIT_AS, which compilers and managed runtimes routinely exceed with
/// modest resident memory), not per tree. The host's wall timeout plus
/// process-group kill is the resource fence until a per-tree budget exists.
fn plan(invocation: FenceInvocation) -> FenceAction {
    let outcome = apply_fence(&invocation.reads, &invocation.writes);
    if invocation.probe {
        return FenceAction::Probe(probe_word(&outcome));
    }
    let may_exec = report_outcome(&outcome);
    FenceAction::Exec {
        may_exec,
        command: invocation.command.unwrap_or_default(),
    }
}

#[cfg(not(test))]
fn run(invocation: FenceInvocation) -> ! {
    match plan(invocation) {
        FenceAction::Probe(word) => {
            println!("{word}");
            exit(0);
        }
        FenceAction::Exec {
            may_exec: false, ..
        } => exit(1),
        FenceAction::Exec { command, .. } => exec_shell(&command),
    }
}

/// The word the host maps onto a fence status. One function so the probe
/// protocol has a single definition shared by every platform this builds
/// for; an unrecognized outcome can never be mistaken for a working fence.
fn probe_word(outcome: &fence::Outcome) -> String {
    match outcome {
        fence::Outcome::Enforced => "enforced".into(),
        fence::Outcome::EnforcedPartial => "enforced-partial".into(),
        fence::Outcome::NotEnforced => "not-enforced".into(),
        fence::Outcome::Unavailable => "unavailable".into(),
        fence::Outcome::Failed(reason) => format!("failed:{reason}"),
    }
}

/// Write the audit line for the outcome and report whether the command may
/// run. A ruleset that failed to apply is fatal: the host reported the
/// session as fenced, so running unfenced would break that promise.
fn report_outcome(outcome: &fence::Outcome) -> bool {
    match outcome {
        fence::Outcome::Enforced => true,
        fence::Outcome::EnforcedPartial => {
            eprintln!(
                "sandbox fence: landlock enforced with a degraded kernel ABI; some filesystem rights are not restricted"
            );
            true
        }
        fence::Outcome::NotEnforced => {
            eprintln!(
                "sandbox fence: landlock supported but ruleset not enforced; running unfenced"
            );
            true
        }
        fence::Outcome::Unavailable => {
            if skipped_by_environment() {
                eprintln!(
                    "sandbox fence: landlock enforcement skipped via HOUYICODER_SANDBOX_NO_ENFORCE (debug builds only); running unfenced"
                );
            }
            true
        }
        fence::Outcome::Failed(reason) => {
            eprintln!("sandbox fence: landlock apply failed: {reason}; refusing to run unfenced");
            false
        }
    }
}

/// Test-suite escape hatch, debug builds only so a release build can never
/// be unfenced through the environment.
fn skipped_by_environment() -> bool {
    #[cfg(debug_assertions)]
    {
        var("HOUYICODER_SANDBOX_NO_ENFORCE").is_ok_and(|value| value == "1")
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

fn apply_fence(reads: &[String], writes: &[String]) -> fence::Outcome {
    if skipped_by_environment() {
        return fence::Outcome::Unavailable;
    }
    fence::apply(reads, writes)
}

#[cfg(unix)]
#[cfg(not(test))]
fn exec_shell(command: &str) -> ! {
    // exec replaces this process image: nothing is spawned, so the process
    // spawn chokepoint does not apply — there is no child to fence or audit.
    #[expect(
        clippy::disallowed_methods,
        reason = "exec replaces this image; no child is spawned"
    )]
    let error = Command::new("/bin/sh").arg("-c").arg(command).exec();
    eprintln!("sandbox fence: exec failed: {error}");
    exit(127);
}

#[cfg(not(test))]
#[cfg(not(unix))]
fn exec_shell(_command: &str) -> ! {
    eprintln!("sandbox fence: no shell entrypoint on this platform");
    exit(2);
}

#[cfg(all(target_os = "linux", feature = "enforce"))]
mod fence {
    use landlock::{
        ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
        path_beneath_rules,
    };

    /// What the ruleset application reported back.
    pub enum Outcome {
        Enforced,
        /// The ruleset is live but the running kernel's ABI predates some of
        /// the requested rights, so those rights are not restricted. The core
        /// path grants have existed since the first ABI, so the fence is real.
        EnforcedPartial,
        NotEnforced,
        Unavailable,
        Failed(String),
    }

    /// Apply the Landlock ruleset to this process. A kernel without Landlock
    /// reports NotEnforced and a refused ruleset reports Failed; neither
    /// aborts the command, and the caller's audit line keeps the gap visible.
    pub fn apply(reads: &[String], writes: &[String]) -> Outcome {
        // System read-only tree: the shell, the dynamic linker, shared libs,
        // config, process and sysfs views. from_read includes Execute so
        // binaries under these trees can run; the device files the runtime
        // opens are added separately.
        const READ_PATHS: &[&str] = &[
            "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/proc", "/sys",
        ];
        const DEV_PATHS: &[&str] = &["/dev/null", "/dev/zero", "/dev/random", "/dev/urandom"];

        // Target a recent ABI; the crate's default BestEffort compatibility
        // degrades on older kernels instead of failing the ruleset.
        let abi = ABI::V6;
        let result = (|| {
            let ruleset = Ruleset::default().handle_access(AccessFs::from_all(abi))?;
            let created = ruleset.create()?;
            let created = created
                .add_rules(path_beneath_rules(READ_PATHS, AccessFs::from_read(abi)))?
                .add_rules(path_beneath_rules(DEV_PATHS, AccessFs::from_all(abi)))?;
            let created = if writes.is_empty() {
                created
            } else {
                created.add_rules(path_beneath_rules(
                    writes.iter().map(String::as_str),
                    AccessFs::from_all(abi),
                ))?
            };
            let created = if reads.is_empty() {
                created
            } else {
                created.add_rules(path_beneath_rules(
                    reads.iter().map(String::as_str),
                    AccessFs::from_read(abi),
                ))?
            };
            let status = created.restrict_self()?;
            Ok::<_, landlock::RulesetError>(status)
        })();
        match result {
            Ok(status) if matches!(status.ruleset, RulesetStatus::FullyEnforced) => {
                Outcome::Enforced
            }
            Ok(status) if matches!(status.ruleset, RulesetStatus::PartiallyEnforced) => {
                Outcome::EnforcedPartial
            }
            Ok(_) => Outcome::NotEnforced,
            Err(error) => Outcome::Failed(error.to_string()),
        }
    }
}

#[cfg(all(target_os = "linux", not(feature = "enforce")))]
#[allow(dead_code, reason = "the unfenced build only reports unavailable")]
mod fence {
    /// What the ruleset application reported back.
    pub enum Outcome {
        Enforced,
        EnforcedPartial,
        NotEnforced,
        Unavailable,
        Failed(String),
    }

    pub fn apply(_reads: &[String], _writes: &[String]) -> Outcome {
        Outcome::Unavailable
    }
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code, reason = "the non-Linux build only reports unavailable")]
mod fence {
    /// What the ruleset application reported back.
    pub enum Outcome {
        Enforced,
        EnforcedPartial,
        NotEnforced,
        Unavailable,
        Failed(String),
    }

    pub fn apply(_reads: &[String], _writes: &[String]) -> Outcome {
        Outcome::Unavailable
    }
}

#[cfg(test)]
mod tests;
