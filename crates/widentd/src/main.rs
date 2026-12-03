// SPDX-License-Identifier: Apache-2.0
//! The daemon's entry point.

use widentd::{
    log::{self, Level},
    options::{ArgumentError, Options, PROGRAM, Source},
    run,
    replay::run_replay,
    runtime::RuntimeError,
};

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let options = match Options::parse(&arguments) {
        Ok(options) => options,
        Err(ArgumentError::Help) => {
            println!("{}", widentd::options::usage());
            return;
        }
        Err(error) => {
            eprintln!("{PROGRAM}: {error}");
            std::process::exit(2);
        }
    };
    let outcome = match &options.source {
        Source::Replay(path) => wident_testkit::trace::read(path)
            .map_err(|error| RuntimeError::new("the trace cannot be read", error))
            .and_then(|records| run_replay(options, records)),
        Source::Live => run(options),
    };
    if let Err(error) = outcome {
        log::log(Level::Error, format_args!("{error}"));
        let mut cause = std::error::Error::source(&error);
        while let Some(inner) = cause {
            log::log(Level::Error, format_args!("caused by: {inner}"));
            cause = inner.source();
        }
        std::process::exit(1);
    }
}
