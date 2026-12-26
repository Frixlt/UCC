// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared durable transaction journal primitive (`A1-RC-002`).
//!
//! Provides [`JournalTransactionGuard`], a single RAII journal lifecycle primitive shared
//! between [`crate::tx::ProfileTxEngine`] and live daemon profile producers (such as `uccd`'s
//! `DurableProfileJournalGuard`). Guarantees:
//! 1. Durable `NotStarted` intent batch is fsynced before any hardware dispatch.
//! 2. Durable `Dispatched` commit fence can be persisted before terminal hardware/persistence step.
//! 3. Terminal batch (`ConfirmedApplied` / `Compensated` / `ConfirmedNotApplied` / `OutcomeUnknown`)
//!    marks the guard completed.
//! 4. Unfinished drop (panic/unwind/early return) leaves the durable `NotStarted` / `Dispatched`
//!    record unresolved on disk so the next restart fails closed (`durability_unknown = true`).

use std::io;
use std::path::Path;

use ucc_core::execution::{JournalEntry, WriteState};

use crate::journal::TxJournal;

/// Ensures `path`'s parent directory exists and fsyncs the parent directory on Unix
/// so atomic renames and newly created journal/settings files are crash-durable (`F-36`).
pub fn ensure_parent_dir_durable(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut b = std::fs::DirBuilder::new();
                b.recursive(true).mode(0o700);
                b.create(p)?;
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(p)?;
            }
            p
        }
        _ => Path::new("."),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // RATIONALE: low-level directory fsync opens with explicit O_NOFOLLOW | O_DIRECTORY | O_NONBLOCK | O_CLOEXEC.
        #[allow(clippy::disallowed_methods)]
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(parent)?;
        if !dir.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("journal parent '{}' is not a directory", parent.display()),
            ));
        }
        dir.sync_all()?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const WIN_FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const WIN_FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const WIN_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        const ERROR_INVALID_FUNCTION: i32 = 1;
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_NOT_SUPPORTED: i32 = 50;
        let flags = WIN_FILE_FLAG_BACKUP_SEMANTICS | WIN_FILE_FLAG_OPEN_REPARSE_POINT;
        #[allow(clippy::disallowed_methods)]
        // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT parent dir sync
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags)
            .open(parent)
            .or_else(|err| {
                if matches!(
                    err.raw_os_error(),
                    Some(ERROR_INVALID_FUNCTION | ERROR_ACCESS_DENIED)
                ) {
                    #[allow(clippy::disallowed_methods)]
                    // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT read-only fallback
                    std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(flags)
                        .open(parent)
                } else {
                    Err(err)
                }
            })?;
        let meta = dir.metadata()?;
        if (meta.file_attributes() & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "journal parent '{}' is not a regular directory",
                    parent.display()
                ),
            ));
        }
        match dir.sync_all() {
            Ok(()) => {}
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(ERROR_INVALID_FUNCTION | ERROR_ACCESS_DENIED | ERROR_NOT_SUPPORTED)
                ) => {}
            Err(err) => return Err(err),
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = parent;
    }
    Ok(())
}

/// Opens an existing file at `path` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` (Unix) or
/// `FILE_FLAG_OPEN_REPARSE_POINT` (Windows), verifies regular file (`meta.is_file()`),
/// enforces `meta.len() <= max_bytes`, and performs a bounded read (`W1-07`, `RC-P04`, `W2-P1-13`).
pub(crate) fn read_regular_file_bounded(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> io::Result<Vec<u8>> {
    use std::io::Read;

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const WIN_FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(WIN_FILE_FLAG_OPEN_REPARSE_POINT);
    }
    // RATIONALE: low-level journal open uses O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC (or Windows reparse flag).
    #[allow(clippy::disallowed_methods)]
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const WIN_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if (meta.file_attributes() & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{label} path '{}' must not be a reparse point",
                    path.display()
                ),
            ));
        }
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} path '{}' must be a regular file", path.display()),
        ));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} exceeds maximum allowed size ({max_bytes} bytes)"),
        ));
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if (buf.len() as u64) > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} exceeds maximum allowed size ({max_bytes} bytes)"),
        ));
    }
    Ok(buf)
}

/// Shared RAII durable journal transaction lifecycle guard (`A1-RC-002`).
pub struct JournalTransactionGuard<'a> {
    journal: &'a TxJournal,
    tx_id: u64,
    intent_entries: Vec<JournalEntry>,
    dispatched: bool,
    completed: bool,
}

impl<'a> JournalTransactionGuard<'a> {
    /// Writes a durable `NotStarted` intent batch before hardware dispatch.
    ///
    /// Rejects empty intent batches or non-`NotStarted` initial entries fail-closed.
    pub fn begin(
        journal: &'a TxJournal,
        tx_id: u64,
        intent_entries: Vec<JournalEntry>,
    ) -> io::Result<Self> {
        if intent_entries.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "JournalTransactionGuard requires at least one intent entry",
            ));
        }
        if intent_entries
            .iter()
            .any(|e| e.state != WriteState::NotStarted)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "JournalTransactionGuard::begin entries must start in WriteState::NotStarted",
            ));
        }
        journal.append_durable_batch(tx_id, &intent_entries)?;
        Ok(Self {
            journal,
            tx_id,
            intent_entries,
            dispatched: false,
            completed: false,
        })
    }

    /// Returns the transaction ID bound to this guard.
    #[must_use]
    pub fn tx_id(&self) -> u64 {
        self.tx_id
    }

    /// Returns whether `mark_dispatched` has succeeded.
    #[must_use]
    pub fn is_dispatched(&self) -> bool {
        self.dispatched
    }

    /// Transitions all bound intent entries to `WriteState::Dispatched` and persists durably.
    pub fn mark_dispatched(&mut self) -> io::Result<()> {
        if self.completed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot mark already-completed journal transaction as Dispatched",
            ));
        }
        if self.dispatched {
            return Ok(());
        }
        let batch: Vec<JournalEntry> = self
            .intent_entries
            .iter()
            .cloned()
            .map(|mut e| {
                e.state = WriteState::Dispatched;
                e
            })
            .collect();
        self.journal.append_durable_batch(self.tx_id, &batch)?;
        self.dispatched = true;
        Ok(())
    }

    /// Persists a terminal batch matching the bound intent identities (`op_id`, `resource`,
    /// `expected_resource_rev`) and disarms the unfinished-drop fail-closed sentinel.
    pub fn finish(mut self, terminal_entries: &[JournalEntry]) -> io::Result<()> {
        if terminal_entries.len() != self.intent_entries.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "terminal journal batch length must match intent batch",
            ));
        }
        for (intent, term) in self.intent_entries.iter().zip(terminal_entries.iter()) {
            if intent.op_id != term.op_id
                || intent.resource != term.resource
                || intent.expected_resource_rev != term.expected_resource_rev
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "terminal journal entry mutated immutable intent identity",
                ));
            }
            if matches!(
                term.state,
                WriteState::NotStarted | WriteState::Dispatched | WriteState::CompensationPending
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "JournalTransactionGuard::finish requires terminal WriteState, got {:?}",
                        term.state
                    ),
                ));
            }
        }
        self.journal
            .append_durable_batch(self.tx_id, terminal_entries)?;
        self.completed = true;
        Ok(())
    }

    /// Convenience helper: finishes all bound intent entries with the same terminal `WriteState`.
    pub fn finish_all_with_state(self, state: WriteState) -> io::Result<()> {
        let batch: Vec<JournalEntry> = self
            .intent_entries
            .iter()
            .cloned()
            .map(|mut e| {
                e.state = state;
                e
            })
            .collect();
        self.finish(&batch)
    }
}

impl Drop for JournalTransactionGuard<'_> {
    fn drop(&mut self) {
        // Intentionally leaves the durable `NotStarted` or `Dispatched` intent record
        // unresolved on disk if dropped unfinished (panic/unwind), ensuring fail-closed
        // recovery on next daemon restart.
        let _ = (self.completed, self.dispatched);
    }
}
