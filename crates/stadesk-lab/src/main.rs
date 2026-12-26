mod app;
mod capture;
mod host;
mod options;
mod session;

use std::process::ExitCode;

use options::Options;

const USAGE: &str = "usage: stadesk-lab <session|host|app|capture> [--scene static|mouse|typing|motion|video|resize] \
[--size WxH] [--seconds N] [--route direct|relay] [--delay-ms N] [--bandwidth-kbps N] [--slow-side both|viewer] \
[--viewer ready|legacy|late] [--decoder-delay-ms N] [--threads N] [--speed 0-9] [--capture-fps N] [--repeat N] [--record FILE] [--app BINARY] [--host-app BINARY] [--work DIR]";

#[tokio::main]
async fn main() -> ExitCode {
    let options = match Options::parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(problem) => {
            eprintln!("{problem}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut passed = true;
    for _ in 0..options.repeat {
        let outcome = match options.command.as_str() {
            "session" => session::run(&options).await,
            "host" => host::run(&options),
            "app" => app::run(&options).await,
            "capture" => capture::run(&options),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        };
        match outcome {
            Ok(report) => {
                passed &= report["result"] != "FAIL";
                println!("{report}");
            }
            Err(error) => {
                eprintln!("lab failure: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
