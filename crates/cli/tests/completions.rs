//! `codesmith completion <shell>` prints that shell's completion script.
//! The in-crate smoke test only proved the generator does not panic; over
//! the real binary every shell gets its own non-empty script naming the
//! binary, and an unknown shell is a usage error rather than an empty
//! success piped into a shell.

use std::process::{Command, Output};

fn completions(shell: &str) -> Output {
    let home = tempfile::tempdir().expect("scratch CODESMITH_HOME");
    Command::new(env!("CARGO_BIN_EXE_codesmith"))
        .args(["completion", shell])
        .env("CODESMITH_HOME", home.path())
        .output()
        .expect("run codesmith completion")
}

#[test]
fn every_shell_gets_its_own_script_naming_the_binary() {
    let mut seen = std::collections::HashSet::new();
    for shell in ["bash", "fish", "zsh", "powershell", "elvish"] {
        let out = completions(shell);
        assert!(
            out.status.success(),
            "{shell}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let script = String::from_utf8(out.stdout).expect("a completion script is UTF-8");
        assert!(
            !script.is_empty(),
            "{shell}: an empty script completes nothing"
        );
        assert!(
            script.contains("codesmith"),
            "{shell}: the script must name the binary"
        );
        assert!(
            seen.insert(script),
            "{shell}: each shell needs its own script"
        );
    }
}

#[test]
fn an_unknown_shell_is_a_usage_error() {
    let out = completions("tcsh");
    assert_eq!(out.status.code(), Some(2), "a usage error exits 2");
    assert!(
        out.stdout.is_empty(),
        "nothing is piped into a shell on a usage error"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("tcsh"),
        "the error names the rejected value: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
