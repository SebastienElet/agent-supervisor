use std::{error::Error, process::Command};

#[test]
fn help_lists_the_three_commands() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("--help")
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = String::from_utf8(output.stdout)?;
    for command in ["route", "digest", "run"] {
        assert!(
            help.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "{command} is missing from help: {help}"
        );
    }
    Ok(())
}

#[test]
fn unimplemented_commands_fail_explicitly() -> Result<(), Box<dyn Error>> {
    for command in ["route", "digest", "run"] {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .arg(command)
            .output()?;

        assert_eq!(output.status.code(), Some(1), "{command}");
        assert!(output.stdout.is_empty(), "{command}");
        assert_eq!(
            output.stderr,
            format!("{command}: not implemented yet\n").as_bytes()
        );
    }
    Ok(())
}
