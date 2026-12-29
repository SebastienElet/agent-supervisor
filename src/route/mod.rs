use std::{
    io::{self, Write},
    process::ExitCode,
};

use agent_supervisor_process::route::route_default;

#[must_use]
pub(crate) fn run_cli(json: bool) -> ExitCode {
    let decision = route_default();
    let mut stdout = io::stdout().lock();
    let write_result = if json {
        match serde_json::to_string(&decision) {
            Ok(serialized) => writeln!(stdout, "{serialized}"),
            Err(err) => {
                let _ = writeln!(
                    io::stderr().lock(),
                    "route: failed to serialize JSON: {err}"
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        writeln!(stdout, "{}", decision.agent)
    };

    if let Err(err) = write_result {
        let _ = writeln!(io::stderr().lock(), "route: failed to write stdout: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
