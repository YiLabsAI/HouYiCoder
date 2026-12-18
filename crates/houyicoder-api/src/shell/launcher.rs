//! The programs that run the command written after their own options, and how
//! their options are stepped over. One table serves both the permission scan
//! and the interpreter analyzer, so a launcher missing from it is a visible
//! coverage gap rather than a second list drifting from the first.

/// A program that runs the command written after its own options rather than
/// being the command. The launcher and its options are stepped over so the
/// launched program stands where the shell will start it.
struct Launcher {
    name: &'static str,
    /// The launcher's options that consume the following word as their value.
    value_flags: &'static [&'static str],
    /// The bare operands between the options and the program.
    operands_before_program: usize,
    /// Whether the launched program runs with elevated privileges.
    escalates: bool,
}

impl Launcher {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            value_flags: &[],
            operands_before_program: 0,
            escalates: false,
        }
    }

    const fn with_values(name: &'static str, value_flags: &'static [&'static str]) -> Self {
        Self {
            name,
            value_flags,
            operands_before_program: 0,
            escalates: false,
        }
    }

    const fn with_operand(name: &'static str, value_flags: &'static [&'static str]) -> Self {
        Self {
            name,
            value_flags,
            operands_before_program: 1,
            escalates: false,
        }
    }

    const fn escalating(name: &'static str, value_flags: &'static [&'static str]) -> Self {
        Self {
            name,
            value_flags,
            operands_before_program: 0,
            escalates: true,
        }
    }
}

/// The launchers this scan steps over. The list is read as one rule: a program
/// that runs the words after its own options is stepped over, because the
/// command the shell starts is the one those words name.
const LAUNCHERS: &[Launcher] = &[
    Launcher::new("arch"),
    Launcher::new("busybox"),
    Launcher::with_values("caffeinate", CAFFEINATE_VALUE_FLAGS),
    Launcher::with_operand("chroot", &["--userspec", "--groups"]),
    Launcher::new("command"),
    Launcher::escalating("doas", &["-u"]),
    Launcher::with_values("env", ENV_VALUE_FLAGS),
    Launcher::with_values("exec", &["-a"]),
    Launcher::with_values(
        "fakeroot",
        &[
            "-l",
            "-i",
            "-s",
            "-b",
            "--lib",
            "--faked",
            "--save-file",
            "--fd-base",
        ],
    ),
    Launcher::with_values(
        "ionice",
        &["-c", "-n", "-p", "--class", "--classdata", "--pid"],
    ),
    Launcher::with_values("nice", NICE_VALUE_FLAGS),
    Launcher::new("nohup"),
    Launcher::escalating("pkexec", &["--user"]),
    Launcher::with_values("proxychains", &["-f"]),
    Launcher::with_values("proxychains4", &["-f"]),
    Launcher::with_operand(
        "script",
        &[
            "-c",
            "-e",
            "-t",
            "-o",
            "-I",
            "-O",
            "-T",
            "--command",
            "--log-out",
            "--log-in",
            "--timing",
        ],
    ),
    Launcher::new("setsid"),
    Launcher::with_values(
        "stdbuf",
        &["-i", "-o", "-e", "--input", "--output", "--error"],
    ),
    Launcher::with_values(
        "strace",
        &[
            "-o",
            "-e",
            "-p",
            "-P",
            "-s",
            "-u",
            "-a",
            "-b",
            "-E",
            "-I",
            "-X",
            "-O",
            "--output",
            "--expr",
            "--trace",
            "--attach",
            "--string-limit",
            "--columns",
            "--user",
            "--syscall",
            "--env",
        ],
    ),
    Launcher::escalating(
        "sudo",
        &[
            "-u",
            "-g",
            "-p",
            "-C",
            "-D",
            "-h",
            "-r",
            "-t",
            "-U",
            "-T",
            "--user",
            "--group",
            "--prompt",
            "--close-from",
            "--chdir",
            "--role",
            "--type",
            "--other-user",
            "--host",
        ],
    ),
    Launcher::with_operand("taskset", &["-c", "--cpu-list"]),
    Launcher::with_values("time", TIME_VALUE_FLAGS),
    Launcher::with_values("timeout", TIMEOUT_VALUE_FLAGS),
    Launcher::new("unbuffer"),
    Launcher::with_values("watch", &["-n", "--interval"]),
    Launcher::with_values(
        "xvfb-run",
        &[
            "-e",
            "-f",
            "-n",
            "-p",
            "-s",
            "-w",
            "--error-file",
            "--auth-file",
            "--server-num",
            "--server-protocol",
            "--server-args",
            "--wait",
        ],
    ),
];

/// The wrapper options that consume the following word as their value.
const TIMEOUT_VALUE_FLAGS: &[&str] = &["-k", "-s", "--kill-after", "--signal"];
const ENV_VALUE_FLAGS: &[&str] = &["-C", "-u", "--chdir", "--unset"];
const NICE_VALUE_FLAGS: &[&str] = &["-n", "--adjustment"];
const CAFFEINATE_VALUE_FLAGS: &[&str] = &["-t", "-w", "--wait"];
const TIME_VALUE_FLAGS: &[&str] = &["-f", "-o", "--format", "--output"];

fn launcher_name(word: &str) -> &str {
    let file = word.rsplit(['/', '\\']).next().unwrap_or(word);
    file.strip_suffix(".exe").unwrap_or(file)
}

/// The launcher a word names, or None when the word is not one this scan can
/// step over.
fn launcher_at(word: &str) -> Option<&'static Launcher> {
    LAUNCHERS
        .iter()
        .find(|launcher| launcher_name(word).eq_ignore_ascii_case(launcher.name))
}

/// Whether the word names a program that runs the command written after its
/// own arguments rather than being the command.
pub fn is_launcher(word: &str) -> bool {
    launcher_at(word).is_some()
}

/// Whether the launcher at this word runs its program with elevated
/// privileges, so the command that follows carries that escalation.
pub fn launcher_escalates(word: &str) -> bool {
    launcher_at(word).is_some_and(|launcher| launcher.escalates)
}

/// The options of the launcher a word names that consume the following word
/// as their value.
pub fn launcher_value_flags(word: &str) -> &'static [&'static str] {
    launcher_at(word).map(|l| l.value_flags).unwrap_or(&[])
}

/// The index of the program a launcher at index runs, or None when the word is
/// not a launcher this scan can step over.
pub fn wrapped_index(words: &[String], index: usize) -> Option<usize> {
    let launcher = launcher_at(&words[index])?;
    // A query about a program does not run it, so the words after it are not a
    // command the shell starts.
    if launcher.name == "command"
        && words[index + 1..]
            .iter()
            .any(|word| matches!(word.as_str(), "-v" | "-V"))
    {
        return None;
    }
    let mut next = skip_options(words, index + 1, launcher.value_flags);
    match launcher.name {
        // The duration follows timeout's options and is not the program.
        "timeout" => next += 1,
        "env" => {
            while next < words.len() && is_assignment_word(&words[next]) {
                next += 1;
            }
        }
        // A CPU list given as an option already consumed the mask, so no bare
        // operand stands between the options and the program.
        "taskset"
            if words[index + 1..next].iter().any(|word| {
                word == "-c" || word == "--cpu-list" || word.starts_with("--cpu-list=")
            }) => {}
        _ => next += launcher.operands_before_program,
    }
    (next > index && next < words.len()).then_some(next)
}

/// Step past a run of options. A known option that takes a separate value
/// consumes the next word; an option carrying its own value in the same word
/// consumes one; the first word that is not an option ends the run.
pub fn skip_options(words: &[String], start: usize, value_flags: &[&str]) -> usize {
    let mut index = start;
    while index < words.len() {
        let word = &words[index];
        if word == "-" || !word.starts_with('-') {
            break;
        }
        if word.contains('=') {
            index += 1;
            continue;
        }
        if value_flags.contains(&word.as_str()) {
            index += 2;
        } else {
            index += 1;
        }
    }
    index
}

/// The xargs options that consume the following word as their value.
const XARGS_VALUE_FLAGS: &[&str] = &[
    "-E",
    "-I",
    "-J",
    "-L",
    "-P",
    "-a",
    "-d",
    "-n",
    "-s",
    "--arg-file",
    "--delimiter",
    "--max-args",
    "--max-procs",
    "--replace",
];

/// The index of the command xargs runs among the arguments after its name.
pub fn xargs_argument_index(args: &[String]) -> Option<usize> {
    let start = skip_options(args, 0, XARGS_VALUE_FLAGS);
    (start < args.len()).then_some(start)
}

/// The index of the command xargs runs, when the word at index names xargs.
pub(crate) fn xargs_command_index(words: &[String], index: usize) -> Option<usize> {
    if !launcher_name(&words[index]).eq_ignore_ascii_case("xargs") {
        return None;
    }
    xargs_argument_index(&words[index + 1..]).map(|offset| index + 1 + offset)
}

/// The argument ranges of the commands find runs through its exec actions,
/// counted from the first argument after the find word.
pub fn find_exec_argument_ranges(args: &[String]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut at = 0;
    while at < args.len() {
        if matches!(args[at].as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
            let start = at + 1;
            let mut end = start;
            while end < args.len() && !matches!(args[end].as_str(), "+" | ";" | "\\;") {
                end += 1;
            }
            if start < end {
                ranges.push((start, end));
            }
            at = end + 1;
            continue;
        }
        at += 1;
    }
    ranges
}

/// The word ranges of the commands find runs through its exec actions, when
/// the word at index names find.
pub(crate) fn find_exec_ranges(words: &[String], index: usize) -> Vec<(usize, usize)> {
    if !launcher_name(&words[index]).eq_ignore_ascii_case("find") {
        return Vec::new();
    }
    find_exec_argument_ranges(&words[index + 1..])
        .into_iter()
        .map(|(start, end)| (index + 1 + start, index + 1 + end))
        .collect()
}

/// Whether a word is a leading environment assignment rather than a command.
pub fn is_assignment_word(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}
