use std::{sync::LazyLock, time::Duration};

use gen_lsp_types as lsp;
use nib_eval::shellcheck::ShellCheck;
use nib_lint::{Severity, Tag};

use crate::{Client, Document, Error, Handler, Lines, Snapshot};

pub(crate) const SOURCE: &str = "nib";

/// LSP requires a location for related information. Anchor notes without
/// a range to the diagnostic itself.
#[must_use]
pub(crate) fn to_lsp(
  document: &Document,
  lines: &Lines,
  diagnostic: &nib_lint::Diagnostic,
) -> lsp::Diagnostic {
  let range = lines.range(diagnostic.range);
  let related = diagnostic
    .notes
    .iter()
    .map(|note| {
      lsp::DiagnosticRelatedInformation {
        location: lsp::Location {
          uri:   document.uri.clone(),
          range: note.range.map_or(range, |note| lines.range(note)),
        },
        message:  note.message.clone(),
      }
    })
    .collect::<Vec<_>>();
  let tags = diagnostic
    .tags
    .iter()
    .map(|tag| {
      match tag {
        Tag::Unnecessary => lsp::DiagnosticTag::Unnecessary,
        Tag::Deprecated => lsp::DiagnosticTag::Deprecated,
      }
    })
    .collect::<Vec<_>>();
  lsp::Diagnostic {
    range,
    severity: Some(match diagnostic.severity {
      Severity::Error => lsp::DiagnosticSeverity::Error,
      Severity::Warning => lsp::DiagnosticSeverity::Warning,
      Severity::Hint => lsp::DiagnosticSeverity::Hint,
    }),
    code: Some(lsp::Code::String(diagnostic.rule.to_owned())),
    // Rules have no web pages yet; `nib explain <rule>` documents them.
    code_description: None,
    source: Some(SOURCE.to_owned()),
    message: lsp::Message::String(diagnostic.message.clone()),
    tags: (!tags.is_empty()).then_some(tags),
    related_information: (!related.is_empty()).then_some(related),
    data: None,
  }
}

/// Discards stale results for both push and pull diagnostics.
pub(crate) fn document_diagnostics(
  snapshot: Snapshot,
  document: &Document,
) -> Result<Vec<lsp::Diagnostic>, Error> {
  static SHELLCHECK: LazyLock<Option<ShellCheck>> = LazyLock::new(ShellCheck::discover);
  if !document.analysed {
    return Ok(Vec::new());
  }
  let lines = document.lines(snapshot.encoding());
  let pending = nib_lint::prepare_lints(
    &snapshot.db,
    document.file,
    &document.config.lint,
    snapshot.indexed,
    SHELLCHECK.is_some(),
  );
  let cancel = snapshot.cancel.clone();
  // Database writes wait on snapshots. Never keep one while sleeping or
  // waiting for another document's ShellCheck process.
  drop(snapshot);
  let diagnostics = pending.finish(|input| {
    if let Some(edited) = document.edited {
      while edited.elapsed() < Duration::from_millis(200) {
        if !document.is_current() || cancel.is_cancelled() {
          return None;
        }
        std::thread::sleep(Duration::from_millis(10));
      }
    }
    SHELLCHECK
      .as_ref()?
      .check(input, &cancel, || document.is_current())
  });
  document.ensure_current()?;
  if cancel.is_cancelled() {
    return Err(Error::cancelled());
  }
  Ok(
    diagnostics
      .iter()
      .map(|diagnostic| to_lsp(document, &lines, diagnostic))
      .collect(),
  )
}

pub(crate) struct PullDiagnostics;

impl Handler for PullDiagnostics {
  type Request = lsp::DocumentDiagnosticRequest;

  fn capabilities(client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    if client.pull_diagnostics {
      capabilities.diagnostic_provider = Some(lsp::DiagnosticProvider::DiagnosticOptions(
        lsp::DiagnosticOptions {
          identifier:                 Some(SOURCE.to_owned()),
          inter_file_dependencies:    false,
          workspace_diagnostics:      false,
          work_done_progress_options: lsp::WorkDoneProgressOptions::default(),
        },
      ));
    }
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::DocumentDiagnosticParams,
  ) -> Result<lsp::DocumentDiagnosticReport, Error> {
    // Zed can pull outside the buffer's lifetime during a restart. An
    // empty report then, or one before the index is ready, is temporary.
    let document = snapshot.open_document(&params.text_document.uri);
    let result_id = document
      .filter(|_| snapshot.indexed)
      .map(|document| document.revision.to_string());
    if let Some(result_id) = &result_id
      && params.previous_result_id.as_ref() == Some(result_id)
    {
      return Ok(
        lsp::DocumentDiagnosticReport::RelatedUnchangedDocumentDiagnosticReport(
          lsp::RelatedUnchangedDocumentDiagnosticReport {
            related_documents:                    None,
            unchanged_document_diagnostic_report: lsp::UnchangedDocumentDiagnosticReport {
              result_id: result_id.clone(),
            },
          },
        ),
      );
    }
    let items = match document.cloned() {
      Some(document) => document_diagnostics(snapshot, &document)?,
      None => Vec::new(),
    };
    Ok(
      lsp::DocumentDiagnosticReport::RelatedFullDocumentDiagnosticReport(
        lsp::RelatedFullDocumentDiagnosticReport {
          related_documents:               None,
          full_document_diagnostic_report: lsp::FullDocumentDiagnosticReport { result_id, items },
        },
      ),
    )
  }
}
