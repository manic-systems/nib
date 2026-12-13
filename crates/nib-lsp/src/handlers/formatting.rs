use std::{
  io::{Read, Write},
  path::Path,
  process::{Command, Stdio},
  thread,
  time::Duration,
};

use gen_lsp_types as lsp;
use nib_analysis::config::{FormatCommand, KnownFormatter};

use crate::{Client, Error, Handler, Snapshot};

pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct Formatting;

impl Handler for Formatting {
  type Request = lsp::DocumentFormattingRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.document_formatting_provider = Some(lsp::DocumentFormattingProvider::Bool(true));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::DocumentFormattingParams,
  ) -> Result<Option<Vec<lsp::TextEdit>>, Error> {
    let document = snapshot.document(&params.text_document.uri)?.clone();
    let lines = document.lines(snapshot.encoding());
    // The formatter does not need the database, and holding it would make
    // edits wait for the formatter.
    drop(snapshot);
    let argv = command(document.config.format.command.as_ref())?;
    let dir = document
      .path
      .parent()
      .filter(|dir| dir.is_dir())
      .or(document.config.root.as_deref());
    let formatted = run(&argv, dir, &document.text, TIMEOUT)?;
    document.ensure_current()?;
    Ok(Some(lines.minimal_edit(&formatted).into_iter().collect()))
  }
}

/// Without an explicit command, try `nixfmt` then `alejandra` on PATH.
fn command(configured: Option<&FormatCommand>) -> Result<Vec<String>, Error> {
  let known = |formatter| {
    match formatter {
      KnownFormatter::Nixfmt => vec!["nixfmt".to_owned()],
      KnownFormatter::Alejandra => {
        vec!["alejandra".to_owned(), "--quiet".to_owned(), "-".to_owned()]
      },
    }
  };
  match configured {
    Some(FormatCommand::Known(formatter)) => Ok(known(*formatter)),
    Some(FormatCommand::Argv(argv)) if argv.is_empty() => {
      Err(Error::request_failed("`[format] command` is empty"))
    },
    Some(FormatCommand::Argv(argv)) => Ok(argv.clone()),
    None => {
      [KnownFormatter::Nixfmt, KnownFormatter::Alejandra]
        .into_iter()
        .map(known)
        .find(|argv| {
          argv
            .first()
            .is_some_and(|program| nib_eval::process::resolve(program).is_some())
        })
        .ok_or_else(|| {
          Error::request_failed(
            "no formatter found. Install nixfmt or alejandra, or set `[format] command`",
          )
        })
    },
  }
}

/// Pipe the buffer through the formatter and require UTF-8 output.
/// Include stderr in failures to help diagnose formatter errors.
pub(crate) fn run(
  argv: &[String],
  dir: Option<&Path>,
  input: &str,
  timeout: Duration,
) -> Result<String, Error> {
  let Some((program, arguments)) = argv.split_first() else {
    return Err(Error::request_failed("empty formatter command"));
  };
  let mut command = Command::new(program);
  command
    .args(arguments)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
  if let Some(dir) = dir {
    command.current_dir(dir);
  }
  let mut child = command
    .spawn()
    .map_err(|error| Error::request_failed(format!("could not run `{program}`: {error}")))?;
  let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
  let (sender, receiver) = crossbeam_channel::bounded(1);
  // Each pipe gets its own thread so a formatter filling one pipe while
  // nib writes the other cannot deadlock.
  let input = input.to_owned();
  let writer = thread::spawn(move || {
    if let Some(mut stdin) = stdin {
      // A formatter that exits early closes the pipe; its exit status
      // tells why.
      let _ = stdin.write_all(input.as_bytes());
    }
  });
  let errors = thread::spawn(move || read_all(stderr));
  thread::spawn(move || {
    let _ = sender.send(read_all(stdout));
  });
  let Ok(output) = receiver.recv_timeout(timeout) else {
    let _ = child.kill();
    let _ = child.wait();
    return Err(Error::request_failed(format!(
      "`{program}` timed out after {} s",
      timeout.as_secs()
    )));
  };
  let status = child
    .wait()
    .map_err(|error| Error::request_failed(format!("waiting for `{program}`: {error}")))?;
  let _ = writer.join();
  let errors = errors.join().unwrap_or_default();
  let errors = String::from_utf8_lossy(&errors);
  if !status.success() {
    return Err(Error::request_failed(format!(
      "`{program}` failed ({status}): {}",
      errors.trim()
    )));
  }
  String::from_utf8(output)
    .map_err(|_| Error::request_failed(format!("`{program}` printed invalid UTF-8")))
}

fn read_all(pipe: Option<impl Read>) -> Vec<u8> {
  let mut buffer = Vec::new();
  if let Some(mut pipe) = pipe {
    let _ = pipe.read_to_end(&mut buffer);
  }
  buffer
}
