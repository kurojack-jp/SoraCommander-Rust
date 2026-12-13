use std::io::{self, BufRead, Read, Write};

use crate::launch_ledger::{LaunchLedger, LedgerError, UnresolvedLaunch};

#[derive(Debug)]
pub enum ConsoleError {
    Ledger(LedgerError),
    Io(io::ErrorKind),
}

impl From<LedgerError> for ConsoleError {
    fn from(error: LedgerError) -> Self {
        Self::Ledger(error)
    }
}

impl From<io::Error> for ConsoleError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// List previous-run UNKNOWN rows without any write.
pub fn list_unknown(ledger: &LaunchLedger, mut out: impl Write) -> Result<usize, ConsoleError> {
    let rows = ledger.unresolved()?;
    for row in &rows {
        write_row(row, &mut out)?;
    }
    Ok(rows.len())
}

/// The cutover caller must obtain the local Owner console and exclusive lease.
pub fn resolve_unknown(
    ledger: &mut LaunchLedger, request_id: &str, mut input: impl BufRead, mut out: impl Write,
) -> Result<bool, ConsoleError> {
    let Some(row) = ledger.unresolved()?.into_iter().find(|row| row.request_id == request_id)
    else {
        return Ok(false);
    };
    write_row(&row, &mut out)?;
    writeln!(out, "Check the effects first. Type yes to clear this launch:")?;
    out.flush()?;
    let mut answer = Vec::new();
    input.by_ref().take(6).read_until(b'\n', &mut answer)?;
    if !matches!(answer.as_slice(), b"yes\n" | b"yes\r\n") {
        return Ok(false);
    }
    Ok(ledger.resolve_local(request_id)?)
}

fn write_row(row: &UnresolvedLaunch, out: &mut impl Write) -> io::Result<()> {
    // Labels contain only the program name. Escape controls from local data.
    writeln!(out, "{}  {}  {}", row.request_id, row.started_at, row.label.escape_debug())
}
