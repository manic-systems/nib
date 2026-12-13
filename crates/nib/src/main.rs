//! Nix linter and language server.

mod check;
mod cli;
mod error;
mod format;
mod info;

use std::{
  io::{self, Write},
  process::ExitCode,
};

use crate::{cli::Cli, error::CliError};

fn main() -> ExitCode {
  match run() {
    Ok(code) => code,
    Err(report) => {
      eprintln!("nib: {report}");
      ExitCode::from(2)
    },
  }
}

fn run() -> misstep::Result<ExitCode> {
  let text = match Cli::from_args() {
    Cli::Check { args } => return Ok(check::run(&args)?),
    Cli::Explain { rule } => info::explain(&rule)?,
    Cli::Rules { format } => info::list(format).map_err(CliError::from)?,
    Cli::Lsp => {
      nib_lsp::run_stdio().map_err(CliError::from)?;
      return Ok(ExitCode::SUCCESS);
    },
  };
  write(&mut io::stdout(), &text)?;
  Ok(ExitCode::SUCCESS)
}

// A reader such as `head` can close the pipe before we finish.
fn write(stream: &mut impl Write, text: &str) -> Result<(), CliError> {
  match stream
    .write_all(text.as_bytes())
    .and_then(|()| stream.flush())
  {
    Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(CliError::Output(error)),
    _ => Ok(()),
  }
}
