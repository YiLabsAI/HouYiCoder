//! Tests for the read-only rule and the interpreter code removal.

use super::{
    CodeEffect, CodeFacts, analyze_interpreter_code, is_read_only_program, split_shell_segments,
    without_read_only_code,
};

/// A program that reads what it is given and prints part of it is read-only:
/// it opens files for reading, imports data modules, and names none of the
/// primitives that would write, start a program, or reach the network.
#[test]
fn test_data_program_reads_only() {
    for code in [
        "import json",
        "open('x')",
        "open('x',encoding='utf-8')",
        "import json; print(json.loads('{}'))",
        "for i,line in enumerate(open('x',encoding='utf-8',errors='ignore'),1): print(i)",
        "import os; print(os.environ['HOME'])",
        "d={}; print(d.get('a',{}))",
        "hits=[]; hits.append(('a','b','c'))",
    ] {
        assert!(is_read_only_program(code), "should read: {code}");
    }
    let body = "import json\npath='log.jsonl'\nhits=[]\nfor i,line in enumerate(open(path,encoding='utf-8',errors='ignore'),1):\n    if 'git push origin dev' in line or 'git push origin main' in line:\n        try: e=json.loads(line)\n        except: continue\n        ev=e.get('event',{})\n        t=ev.get('type') or ev.get('event') or list(ev)[:1]\n        hits.append((i,t,line[:260]))\nprint('push lines:',len(hits))\nfor h in hits[:12]: print(h[0],h[1],h[2][:200].replace('\\n',' '))";
    assert!(
        is_read_only_program(body),
        "a log parser reads only: {body}"
    );
    // An update mode opens for writing, so it is not a read however harmless
    // the rest of the call looks.
    assert!(
        !is_read_only_program("open('x','r+')"),
        "an update mode writes"
    );
}

/// The path a read-only program reaches may itself be the exposure: a startup
/// file, a private key, or the settings store carries the account and the
/// instructions every later turn reads. The path sits inside a string
/// literal, so the read-only scan is the only rule that sees it.
#[test]
fn test_credential_path_refused() {
    // A credential read is still the user's decision: a secret line or a
    // startup file is not a plain read however the open is spelled.
    for code in [
        "print(open('/home/alice/.ssh/id_rsa').read())",
        "print(open('/home/alice/.aws/credentials').read())",
        "print(open('/home/alice/.bashrc').read())",
    ] {
        assert!(!is_read_only_program(code), "not a plain read: {code}");
    }
    // A protected control file read is refused: the body cannot prove a
    // control-plane read stays a read. A memory or instruction file read only
    // inspects it, so that read passes while a write fails.
    assert!(
        !is_read_only_program("print(open('.houyicoder/settings.json').read())"),
        "a control read still asks"
    );
    for code in [
        "print(open('AGENTS.md').read())",
        "print(open('.houyicoder/projects/p/memory/notes.md').read())",
    ] {
        assert!(
            is_read_only_program(code),
            "a protected read is plain: {code}"
        );
    }
    assert!(
        !is_read_only_program("f = open('AGENTS.md', 'w'); f.write('x')"),
        "a protected write is not a plain read"
    );
    assert!(
        is_read_only_program("print(open('report.json').read())"),
        "an ordinary file still reads"
    );
}

/// The corpus is the one rule table for every caller, so a line added here is
/// judged once and the verdict is the one each caller must reach.
#[test]
fn test_read_only_corpus_matches() {
    let corpus = include_str!("../../../tests/fixtures/read_only_code.txt");
    let mut entries = 0;
    for line in corpus.lines() {
        let Some((verdict, code)) = line.split_once('|') else {
            continue;
        };
        entries += 1;
        assert_eq!(
            is_read_only_program(code),
            verdict == "read",
            "corpus says {verdict}: {code}"
        );
    }
    assert!(entries > 20, "the corpus must cover the rules: {entries}");
}

/// The separators inside a one-liner are why the body is removed rather than
/// skipped: a caller splits the command on them, and a body left in place
/// would be cut into segments the caller reads as commands.
#[test]
fn test_inline_code_removed() {
    let command = "python3 -c \"import json; print(json.loads('{}'))\" && git status";
    let out = without_read_only_code(command).expect("a reader is verified");
    assert!(!out.contains("json.loads"), "the body is gone: {out}");
    assert!(out.contains("git status"), "the rest is kept: {out}");
    assert!(
        without_read_only_code("python3 -c 'import shutil; shutil.rmtree(\"/x\")'").is_none(),
        "a writer is not verified"
    );
}

/// A quoted heredoc is the shape a parser arrives in on the session's own
/// commands, so the removal has to read the body and the closing delimiter.
#[test]
fn test_heredoc_body_removed() {
    let command = "curl -sL -o /tmp/x.html https://untrusted.example.com && python3 - <<'EOF'\nimport json,sys\nd=json.load(sys.stdin)\nprint(len(d))\nEOF";
    let out = without_read_only_code(command).expect("a parser is verified");
    assert!(!out.contains("json.load"), "the body is gone: {out}");
    assert!(out.contains("curl -sL"), "the fetch is kept: {out}");
    assert!(!out.contains("EOF"), "the delimiter line is gone: {out}");
}

/// The shell expands an unquoted body before the program reads it, so the
/// text the program runs is not the text the rule judged.
#[test]
fn test_unquoted_heredoc_refused() {
    let command = "python3 <<EOF\nimport json\nprint($HOME)\nEOF";
    assert!(without_read_only_code(command).is_none());
    let several = "python3 - <<'A' <<'B'\nimport json\nA\nimport json\nB";
    assert!(
        without_read_only_code(several).is_none(),
        "two bodies cannot both be the input"
    );
}

/// A body whose closing delimiter never appears never ends, so the command
/// text after it is unknown rather than read-only.
#[test]
fn test_unterminated_heredoc_refused() {
    let command = "python3 - <<'EOF'\nimport json\nprint(1)";
    assert!(without_read_only_code(command).is_none());
}

/// A verified parser may not open a protected file, because the body is the
/// input rather than the command line the other checks read.
#[test]
fn test_credential_heredoc_refused() {
    let command = "python3 - <<'EOF'\nprint(open('/home/alice/.ssh/id_rsa').read())\nEOF";
    assert!(without_read_only_code(command).is_none());
}

/// A word that is not an interpreter is left where it is, so the caller reads
/// the command as written.
#[test]
fn test_other_words_kept() {
    for command in ["grep python3 notes.txt", "git status"] {
        assert_eq!(without_read_only_code(command).as_deref(), Some(command));
    }
}

/// Importing os.path still binds os to the os module, so the other os
/// attributes remain reachable and keep their effects.
#[test]
fn test_os_path_import_effects() {
    let spawn = analyze_interpreter_code("python", "import os.path; os.system('id')");
    assert!(spawn.has(CodeEffect::SpawnsProcess), "{spawn:?}");
    assert!(!is_read_only_program("import os.path; os.system('id')"));
    let signal = analyze_interpreter_code("python", "import os.path; os.kill(1, 9)");
    assert!(signal.has(CodeEffect::SendsSignal), "{signal:?}");
}

/// A backslash line continuation joins an import statement, so the name it
/// binds is the primitive the next line calls.
#[test]
fn test_import_continuation_effect() {
    let facts = analyze_interpreter_code("python", "from os import \\\n kill\nkill(1, 9)");
    assert!(facts.has(CodeEffect::SendsSignal), "{facts:?}");
}

/// A language without a deterministic analyzer is never reported as a plain
/// reader, and its named tools still produce their effects.
#[test]
fn test_opaque_language_refused() {
    let write = analyze_interpreter_code("node", "require('fs').writeFileSync('x','y')");
    assert!(!write.is_read_only(), "{write:?}");
    let network = analyze_interpreter_code("node", "fetch('https://x')");
    assert!(network.has(CodeEffect::Network), "{network:?}");
    assert!(!network.is_read_only(), "{network:?}");
}

/// A call on a module attribute is not the built-in name of the same word:
/// re.compile is the regular expression compiler, while a bare compile call
/// is a primitive the read-only rule refuses.
#[test]
fn test_regex_module_attribute_reads() {
    for code in [
        "import re; p=re.compile('a')",
        "import re; r = re.compile(r'socket|kill|pgid|sudo'); print(r.pattern)",
    ] {
        assert!(is_read_only_program(code), "a regex compile reads: {code}");
    }
    let facts = analyze_interpreter_code("python", "import re; p=re.compile('a')");
    assert!(!facts.has(CodeEffect::Unknown), "{facts:?}");
}

/// A string literal is data the program carries, not a call or a module it
/// uses. Changing a key spelling cannot change the effects it derives.
#[test]
fn test_string_data_unchanged() {
    let original =
        analyze_interpreter_code("python", "d = {'socket': 1, 'kill|pgid': 2}; print(d)");
    let renamed =
        analyze_interpreter_code("python", "d = {'channel': 1, 'stop|group': 2}; print(d)");
    assert_eq!(original, renamed);
    assert!(!original.has(CodeEffect::Network));
    assert!(!original.has(CodeEffect::SendsSignal));
    assert!(!original.has(CodeEffect::Unknown));
}

/// A bare built-in compile call and the builtins attribute both reach code
/// this scan cannot read, so each records Unknown.
#[test]
fn test_builtin_compile_is_unknown() {
    for code in [
        "compile('x', 'f', 'exec')",
        "import builtins; builtins.compile('x', 'f', 'exec')",
    ] {
        let facts = analyze_interpreter_code("python", code);
        assert!(facts.has(CodeEffect::Unknown), "{code}: {facts:?}");
        assert!(!facts.is_read_only(), "{code}");
    }
}

/// The expressions inside an f-string run as code, while its literal pieces
/// stay data. The replacement field is what the analyzer must read.
#[test]
fn test_fstring_expression_is_scanned() {
    let dynamic = analyze_interpreter_code("python", "import os\nf\"{os.system('id')}\"");
    assert!(dynamic.has(CodeEffect::SpawnsProcess), "{dynamic:?}");
    let unknown = analyze_interpreter_code("python", "f\"{__import__('o' + 's')}\"");
    assert!(unknown.has(CodeEffect::Unknown), "{unknown:?}");
    let spawn = analyze_interpreter_code("python", "f\"{__import__('os').system('id')}\"");
    assert!(spawn.has(CodeEffect::SpawnsProcess), "{spawn:?}");
    assert!(!spawn.is_read_only(), "{spawn:?}");
    let literal = analyze_interpreter_code("python", "print(f\"{'socket'}\")");
    assert!(!literal.has(CodeEffect::Network), "{literal:?}");
    assert!(literal.is_read_only(), "{literal:?}");
}

/// Each known library call maps to the effect it produces, so the validators
/// read facts instead of tokenizing the code text again.
#[test]
fn test_effects_classify_calls() {
    let cases: &[(&str, CodeEffect)] = &[
        (
            "import subprocess; subprocess.run(['ls'])",
            CodeEffect::SpawnsProcess,
        ),
        (
            "import socket; s = socket.socket(); s.connect(('1.2.3.4', 80))",
            CodeEffect::Network,
        ),
        ("import os; os.kill(1, 9)", CodeEffect::SendsSignal),
        ("open('x', 'w').write('y')", CodeEffect::WritesFiles),
        (
            "import shutil; shutil.rmtree('/tmp/x')",
            CodeEffect::WritesFiles,
        ),
    ];
    for (code, effect) in cases {
        let facts = analyze_interpreter_code("python", code);
        assert!(facts.has(*effect), "{code}: {facts:?}");
        assert!(!facts.is_read_only(), "{code}");
    }
}

/// A write confined by the kernel stays below confirm, and network reaches
/// past the write fence only while the network axis is open. Dynamic code the
/// scan cannot follow records no reaching effect, so it keeps the countdown
/// tier instead of escalating.
#[test]
fn test_reach_past_fence_rules() {
    let writes = analyze_interpreter_code("python", "open('x', 'w')");
    assert!(!writes.reaches_past_write_fence(false));
    assert!(!writes.reaches_past_write_fence(true));
    let network =
        analyze_interpreter_code("python", "import socket; socket.connect(('1.2.3.4', 80))");
    assert!(network.reaches_past_write_fence(false));
    assert!(!network.reaches_past_write_fence(true));
    let unknown = analyze_interpreter_code("python", "__import__('o' + 's')");
    assert!(unknown.has(CodeEffect::Unknown));
    assert!(!unknown.reaches_past_write_fence(false));
    assert!(!unknown.reaches_past_write_fence(true));
    let signal = analyze_interpreter_code("python", "import os; os.kill(1, 9)");
    assert!(signal.has(CodeEffect::SendsSignal));
    assert!(!signal.reaches_past_write_fence(true));
    let empty = CodeFacts::default();
    assert!(empty.is_read_only());
}

/// tempfile queries only read the configured directory, while the constructors
/// that create a file or directory write.
#[test]
fn test_tempfile_queries_read_only() {
    let query = analyze_interpreter_code("python", "import tempfile; print(tempfile.gettempdir())");
    assert!(query.is_read_only(), "{query:?}");
    for code in [
        "import tempfile; tempfile.mkstemp()",
        "import tempfile; tempfile.NamedTemporaryFile()",
        "import tempfile; tempfile.TemporaryDirectory()",
    ] {
        let facts = analyze_interpreter_code("python", code);
        assert!(facts.has(CodeEffect::WritesFiles), "{code}: {facts:?}");
    }
}

/// An import call with a literal module name is analyzed like an import
/// statement, and a dynamic one stays unknown.
#[test]
fn test_import_call_classifies() {
    let literal = analyze_interpreter_code("python", "__import__('json')");
    assert!(literal.is_read_only(), "{literal:?}");
    let network = analyze_interpreter_code("python", "__import__('socket').socket()");
    assert!(network.has(CodeEffect::Network), "{network:?}");
    let dynamic = analyze_interpreter_code("python", "__import__('so' + 'cket')");
    assert!(dynamic.has(CodeEffect::Unknown), "{dynamic:?}");
}

/// A subprocess call with literal words is judged by the command rules those
/// words would reach in a shell.
#[test]
fn test_subprocess_command_checked() {
    let escalate = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['sudo', 'rm', '-rf', '/'])",
    );
    assert!(escalate.has(CodeEffect::EscalatesPrivilege), "{escalate:?}");
    assert!(escalate.has(CodeEffect::SpawnsProcess), "{escalate:?}");
    let network = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.check_output(['curl', 'https://x'])",
    );
    assert!(network.has(CodeEffect::Network), "{network:?}");
    let secret = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.call(['cat', '.git/config'])",
    );
    assert!(secret.has(CodeEffect::AccessesProtectedPath), "{secret:?}");
    let keyword = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(args=['curl', 'https://x'])",
    );
    assert!(keyword.has(CodeEffect::Network), "{keyword:?}");
    let deletes = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['rm', '-rf', 'build'])",
    );
    assert!(deletes.has(CodeEffect::WritesFiles), "{deletes:?}");
    let shell = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['sh', '-c', 'curl https://x'])",
    );
    assert!(shell.has(CodeEffect::Network), "{shell:?}");
}

/// A program or client name in an argument is not a call to it; only the
/// command position and each wrapping launcher are classified.
#[test]
fn test_command_program_position() {
    let harmless = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['git', 'commit', '-m', 'truncate width'])",
    );
    assert!(
        !harmless.has(CodeEffect::EscalatesPrivilege),
        "{harmless:?}"
    );
    let echo = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['echo', 'curl'])",
    );
    assert!(!echo.has(CodeEffect::Network), "{echo:?}");
    let system = analyze_interpreter_code("python", "import os; os.system('git log --grep sudo')");
    assert!(!system.has(CodeEffect::EscalatesPrivilege), "{system:?}");
    let wrapped =
        analyze_interpreter_code("python", "import os; os.system('env A=1 curl https://x')");
    assert!(wrapped.has(CodeEffect::Network), "{wrapped:?}");
    let escalate = analyze_interpreter_code("python", "import os; os.system('sudo rm -rf /')");
    assert!(escalate.has(CodeEffect::EscalatesPrivilege), "{escalate:?}");
    let nested = analyze_interpreter_code(
        "python",
        "import os; os.system('bash -c \"sudo rm -rf /\"')",
    );
    assert!(nested.has(CodeEffect::EscalatesPrivilege), "{nested:?}");
    for command in [
        "import os; os.system('timeout 5 curl https://x')",
        "import os; os.system('env -u HOME curl https://x')",
        "import subprocess; subprocess.run(['xargs', '-n', '1', 'curl', 'https://x'])",
        "import subprocess; subprocess.run(['curl', url])",
        "import subprocess; subprocess.run(\"sh -c 'curl https://x'\")",
        "import os; os.system('sh -c \"curl https://x\"')",
        "import os; os.system('find . -exec env curl https://x \\\\;')",
    ] {
        let facts = analyze_interpreter_code("python", command);
        assert!(facts.has(CodeEffect::Network), "{command}: {facts:?}");
    }
    let removed = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['sh', '-c', 'rm -rf build'])",
    );
    assert!(removed.has(CodeEffect::WritesFiles), "{removed:?}");
    let message = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['git', 'commit', '-m', 'rm'])",
    );
    assert!(!message.has(CodeEffect::WritesFiles), "{message:?}");
    let quoted_separator = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['git', 'commit', '-m', 'x; curl https://evil'])",
    );
    assert!(
        !quoted_separator.has(CodeEffect::Network),
        "{quoted_separator:?}"
    );
    let quoted_echo = analyze_interpreter_code(
        "python",
        "import os; os.system(\"echo 'a && sudo rm -rf /'\")",
    );
    assert!(
        !quoted_echo.has(CodeEffect::EscalatesPrivilege),
        "{quoted_echo:?}"
    );
}

#[test]
fn test_nested_shell_commands() {
    let branch = analyze_interpreter_code(
        "python",
        "import os; os.system('if true; then sudo rm -rf /; fi')",
    );
    assert!(branch.has(CodeEffect::EscalatesPrivilege), "{branch:?}");
    let nested_commands = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['sh', '-c', 'curl https://evil; sudo rm -rf /'])",
    );
    assert!(
        nested_commands.has(CodeEffect::Network)
            && nested_commands.has(CodeEffect::EscalatesPrivilege),
        "{nested_commands:?}"
    );
    let nested_branch = analyze_interpreter_code(
        "python",
        "import subprocess; subprocess.run(['sh', '-c', 'if true; then curl https://x; fi'])",
    );
    assert!(nested_branch.has(CodeEffect::Network), "{nested_branch:?}");
    let substituted =
        analyze_interpreter_code("python", "import os; os.system('echo \"$(sudo rm)\"')");
    assert!(
        substituted.has(CodeEffect::EscalatesPrivilege),
        "{substituted:?}"
    );
    let nested_substitution = analyze_interpreter_code(
        "python",
        "import os; os.system('bash -c \"echo \\\"$(curl https://x)\\\"\"')",
    );
    assert!(
        nested_substitution.has(CodeEffect::Network),
        "{nested_substitution:?}"
    );
    let combined_flags = analyze_interpreter_code(
        "python",
        "import os; os.system('bash -lc \"sudo rm -rf /\"')",
    );
    assert!(
        combined_flags.has(CodeEffect::EscalatesPrivilege),
        "{combined_flags:?}"
    );
    let option_before_c = analyze_interpreter_code(
        "python",
        "import os; os.system('sh -e -c \"curl https://x\"')",
    );
    assert!(
        option_before_c.has(CodeEffect::Network),
        "{option_before_c:?}"
    );
    let coproc =
        analyze_interpreter_code("python", "import os; os.system('coproc curl https://x')");
    assert!(coproc.has(CodeEffect::Network), "{coproc:?}");
    let combined_option = analyze_interpreter_code(
        "python",
        "import os; os.system('bash -eo pipefail -c \"sudo rm -rf /\"')",
    );
    assert!(
        combined_option.has(CodeEffect::EscalatesPrivilege),
        "{combined_option:?}"
    );
    let long_option = analyze_interpreter_code(
        "python",
        "import os; os.system('bash --norc -c \\\"sudo rm -rf /\\\"')",
    );
    assert!(
        long_option.has(CodeEffect::EscalatesPrivilege),
        "{long_option:?}"
    );
    let other_shell = analyze_interpreter_code(
        "python",
        "import os; os.system('ksh -c \\\"curl https://x\\\"')",
    );
    assert!(other_shell.has(CodeEffect::Network), "{other_shell:?}");
}

/// Command substitution inside a double-quoted string splits into its own
/// commands, and a closing parenthesis inside quotes or backticks does not
/// end the substitution.
#[test]
fn test_command_substitution_quotes() {
    let quoted_parens = analyze_interpreter_code(
        "python",
        "import os; os.system(\"echo \\\"$(echo ')')\\\"; sudo rm -rf /)\")",
    );
    assert!(
        quoted_parens.has(CodeEffect::EscalatesPrivilege),
        "{quoted_parens:?}"
    );
    let substitution_commands = analyze_interpreter_code(
        "python",
        "import os; os.system('echo \"$(true; sudo rm -rf /)\"')",
    );
    assert!(
        substitution_commands.has(CodeEffect::EscalatesPrivilege),
        "{substitution_commands:?}"
    );
    let backtick_parens = analyze_interpreter_code(
        "python",
        "import os; os.system('echo \"$(echo `echo )`; sudo rm -rf /)\"')",
    );
    assert!(
        backtick_parens.has(CodeEffect::EscalatesPrivilege),
        "{backtick_parens:?}"
    );
    let segments = split_shell_segments("echo \"$(echo `echo )`; sudo rm -rf /)\"");
    assert!(
        segments.iter().all(|segment| !segment.contains('`')),
        "{segments:?}"
    );
}

#[test]
fn test_tempfile_wildcard_unknown() {
    let facts = analyze_interpreter_code("python", "from tempfile import *\nmkstemp()");
    assert!(facts.has(CodeEffect::Unknown), "{facts:?}");
    let query = analyze_interpreter_code(
        "python",
        "from tempfile import gettempdir\nprint(gettempdir())",
    );
    assert!(
        !query.has(CodeEffect::WritesFiles) && !query.has(CodeEffect::Unknown),
        "{query:?}"
    );
}
