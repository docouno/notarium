use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Seek, SeekFrom, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use notarium_canonical::{
    JobCompletionOutcome, codec,
    peers::{
        archive_export::{
            ExportChatBody, ExportChatEntry, ExportChatHeader, ExportData, ExportEntry,
            ExportPublication, StoredExport,
        },
        archive_import::ArchiveObjectKind,
    },
};
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{BackupId, ContentDigest},
    model::HistoryScope,
    ports::{CallBudget, Cancellation, ChatInputBody, CompletionFinish, ProviderToolCall},
};
use serde::Serialize;
use tokio::sync::mpsc;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{
    ArchiveJobs,
    artifacts::ScratchDirectory,
    import::check_cancelled,
    worker::{BlockingIo, JobExecution, StopOnDrop, command_budget},
};

const MAX_EXPORT_BYTES: u64 = 32 * 1024 * 1024 * 1024;

enum ZipCommand {
    Blob(String, mpsc::Receiver<Bytes>),
    Chat(String, Box<ExportChatHeader>),
    Entries(Vec<ExportChatEntry>),
}

struct ExportSource {
    hold: BackupId,
    scope: HistoryScope,
    generation: u64,
}

impl ArchiveJobs {
    pub(crate) async fn export(
        &self,
        job: &JobExecution,
    ) -> Result<JobCompletionOutcome, PortError> {
        // A manifest can span thousands of short transactions. Renewal and
        // cancellation stay active throughout, with separate calls for ZIP I/O.
        const MANIFEST_BUDGET: Duration = Duration::from_secs(300);
        let ctx = job.authorize().await?;
        let mut manifest = ctx.clone();
        manifest.budget.remaining = MANIFEST_BUDGET;
        let mut cut = self
            .store()
            .capture_archive_export(&manifest, job.claim())
            .await?;
        let source = ExportSource {
            hold: cut.hold_id.clone(),
            scope: cut.scope.clone(),
            generation: cut.generation,
        };
        let entries = std::mem::take(&mut cut.entries);
        let files = entries.len() as u64;
        // Keep `with_scratch` outside monitoring so any cancellation or privacy
        // invalidation joins the ZIP writer before removing the scratch directory.
        let result = self
            .artifacts()
            .with_scratch(job.io(), |scratch| {
                self.write_export_monitored(job, &ctx.budget, &source, entries, scratch)
            })
            .await;
        let seq = cut.seq;
        let released = cut.release().await;
        let descriptor = result?;
        released?;
        Ok(JobCompletionOutcome::Exported(ExportPublication {
            descriptor,
            cut: seq,
            privacy_generation: source.generation,
            files,
        }))
    }

    async fn write_export_monitored(
        &self,
        job: &JobExecution,
        budget: &CallBudget,
        source: &ExportSource,
        entries: Vec<ExportEntry>,
        scratch: Arc<ScratchDirectory>,
    ) -> Result<StoredExport, PortError> {
        let export_cancel = job.cancellation().child();
        let _stop_export = StopOnDrop(export_cancel.clone());
        let stop_monitor = export_cancel.child();
        let mut export_budget = budget.clone();
        export_budget.cancellation = export_cancel.clone();
        let monitor = async {
            loop {
                tokio::select! {
                    biased;
                    () = stop_monitor.cancelled() => return Ok::<(), PortError>(()),
                    () = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
                if let Err(err) = self
                    .store()
                    .check_export_generation(
                        &command_budget(&export_cancel)?,
                        job.scope(),
                        source.generation,
                    )
                    .await
                {
                    export_cancel.cancel();
                    return Err(err);
                }
            }
        };
        let work = async {
            let result = self
                .write_export(
                    job,
                    &export_budget,
                    &export_cancel,
                    source,
                    entries,
                    scratch,
                )
                .await;
            stop_monitor.cancel();
            result
        };
        let (written, monitored) = tokio::join!(work, monitor);
        reconcile_monitored_export(written, monitored)
    }

    async fn write_export(
        &self,
        job: &JobExecution,
        budget: &CallBudget,
        export_cancel: &Cancellation,
        source: &ExportSource,
        entries: Vec<ExportEntry>,
        scratch: Arc<ScratchDirectory>,
    ) -> Result<StoredExport, PortError> {
        let pool = job.blocking_pool();
        // Isolate internal pipeline cancellation so a producer/writer failure
        // stops only its sibling and never cancels the parent privacy monitor.
        let pipeline_cancel = export_cancel.child();
        let _stop_pipeline = StopOnDrop(pipeline_cancel.clone());
        let mut pipeline_budget = budget.clone();
        pipeline_budget.cancellation = pipeline_cancel.clone();
        let pipeline_io = BlockingIo::Pool(&pool, &pipeline_cancel);
        let chat_taint_mask = run_export_pipeline(
            &scratch,
            pipeline_io,
            &pipeline_cancel,
            MAX_EXPORT_BYTES,
            async |commands| {
                self.produce_zip(
                    job,
                    &pipeline_budget,
                    &pipeline_cancel,
                    source,
                    entries,
                    commands,
                )
                .await
            },
        )
        .await?;
        let export_io = BlockingIo::Pool(&pool, export_cancel);
        let object = self
            .seal_attempt(
                job,
                scratch,
                "export.zip",
                ArchiveObjectKind::Export,
                MAX_EXPORT_BYTES,
                export_io,
            )
            .await?;
        Ok(StoredExport {
            object,
            chat_taint_mask,
        })
    }

    async fn produce_zip(
        &self,
        job: &JobExecution,
        budget: &CallBudget,
        export_cancel: &Cancellation,
        source: &ExportSource,
        entries: Vec<ExportEntry>,
        commands: &mpsc::Sender<ZipCommand>,
    ) -> Result<u32, PortError> {
        let files = entries.len() as u64;
        let mut chat_taint_mask = 0;
        for (index, entry) in entries.into_iter().enumerate() {
            if index % 128 == 0 {
                job.authorize().await?;
            }
            check_cancelled(export_cancel)?;
            let slot = commands.reserve().await.map_err(|_| cancelled())?;
            match entry.data {
                ExportData::Blob(digest) => {
                    let (out, body) = mpsc::channel(2);
                    slot.send(ZipCommand::Blob(entry.path, body));
                    self.store()
                        .stream_export_blob(budget, &source.hold, job.scope(), digest, &out)
                        .await?;
                }
                ExportData::Chat(chat) => {
                    chat_taint_mask |= chat.header.taint_mask();
                    slot.send(ZipCommand::Chat(entry.path, Box::new(chat.header)));
                    self.export_chat_entries(budget, source, chat.entries, commands)
                        .await?;
                }
                ExportData::PagedChat(header, chat) => {
                    chat_taint_mask |= header.taint_mask();
                    slot.send(ZipCommand::Chat(entry.path, Box::new(header)));
                    let mut after = 0;
                    loop {
                        let page = chat.page(self.store(), budget, after).await?;
                        let Some(last) = page.last() else { break };
                        after = last.seq;
                        self.export_chat_entries(budget, source, page, commands)
                            .await?;
                    }
                }
            }
            job.report_progress(index as u64 + 1, Some(files));
        }
        Ok(chat_taint_mask)
    }

    async fn export_chat_entries(
        &self,
        budget: &CallBudget,
        source: &ExportSource,
        entries: Vec<ExportChatEntry>,
        commands: &mpsc::Sender<ZipCommand>,
    ) -> Result<(), PortError> {
        let mut batch = Vec::new();
        let mut batch_bytes = 0usize;
        let flush = async |batch: &mut Vec<ExportChatEntry>,
                           batch_bytes: &mut usize|
               -> Result<(), PortError> {
            if batch.is_empty() {
                return Ok(());
            }
            let slot = commands.reserve().await.map_err(|_| cancelled())?;
            slot.send(ZipCommand::Entries(std::mem::take(batch)));
            *batch_bytes = 0;
            Ok(())
        };
        for mut entry in entries {
            check_cancelled(&budget.cancellation)?;
            match &entry.body {
                ExportChatBody::Blob(digest) => {
                    flush(&mut batch, &mut batch_bytes).await?;
                    // Reserve before reading so a full queue cannot start another CAS read.
                    let slot = commands.reserve().await.map_err(|_| cancelled())?;
                    let text = self.export_chat_blob(budget, source, *digest).await?;
                    entry.body = ExportChatBody::Inline(text);
                    slot.send(ZipCommand::Entries(vec![entry]));
                }
                ExportChatBody::Inline(text) if text.len() > ChatInputBody::MAX_ENTRY_BYTES => {
                    return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
                }
                ExportChatBody::Inline(text) => {
                    let size = text.len().max(1);
                    if !batch.is_empty()
                        && (batch.len() >= ZIP_SLICE_ITEMS || batch_bytes + size > ZIP_SLICE_BYTES)
                    {
                        flush(&mut batch, &mut batch_bytes).await?;
                    }
                    batch_bytes += size;
                    batch.push(entry);
                }
                ExportChatBody::Redacted => {
                    if batch.len() >= ZIP_SLICE_ITEMS {
                        flush(&mut batch, &mut batch_bytes).await?;
                    }
                    batch.push(entry);
                }
            }
        }
        flush(&mut batch, &mut batch_bytes).await
    }

    async fn export_chat_blob(
        &self,
        budget: &CallBudget,
        source: &ExportSource,
        digest: ContentDigest,
    ) -> Result<String, PortError> {
        let (raw, mut chunks) = mpsc::channel(2);
        let read = async {
            let result = self
                .store()
                .stream_export_blob(budget, &source.hold, &source.scope, digest, &raw)
                .await;
            drop(raw);
            result
        };
        let collect = async move {
            let mut bytes = Vec::with_capacity(ChatInputBody::MAX_ENTRY_BYTES);
            while let Some(chunk) = chunks.recv().await {
                if chunk.len() > ChatInputBody::MAX_ENTRY_BYTES - bytes.len() {
                    return Err(PortError::from(DomainError::validation(
                        ValidationReason::BudgetExceeded,
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        };
        let (_, bytes) = tokio::try_join!(read, collect)?;
        String::from_utf8(bytes).map_err(|_| invalid_utf8())
    }
}

const JSONL_CHUNK: usize = 64 * 1024;

// Buffer individual JSON escapes into a caller-reused scratch Vec while
// capping every write to `JSONL_CHUNK` so cancellation is observed between
// chunks without per-entry heap allocations.
struct BufferedJsonlWriter<'a, W> {
    output: &'a mut W,
    buf: &'a mut Vec<u8>,
    cancellation: &'a Cancellation,
    written: usize,
}

fn write_chunked_bytes(
    output: &mut impl Write,
    data: &[u8],
    cancellation: &Cancellation,
    written: &mut usize,
) -> io::Result<()> {
    let mut offset = 0;
    while offset < data.len() {
        if cancellation.is_cancelled() {
            return Err(io::Error::other("archive export cancelled"));
        }
        let chunk_end = (offset + JSONL_CHUNK).min(data.len());
        let n = output.write(&data[offset..chunk_end])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        offset += n;
        *written += n;
    }
    Ok(())
}

impl<W: Write> BufferedJsonlWriter<'_, W> {
    fn flush_buf(&mut self) -> io::Result<()> {
        let res = write_chunked_bytes(self.output, self.buf, self.cancellation, &mut self.written);
        self.buf.clear();
        res
    }
}

impl<W: Write> Write for BufferedJsonlWriter<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.cancellation.is_cancelled() {
            return Err(io::Error::other("archive export cancelled"));
        }
        if data.len() >= JSONL_CHUNK {
            self.flush_buf()?;
            write_chunked_bytes(self.output, data, self.cancellation, &mut self.written)?;
            return Ok(data.len());
        }
        if self.buf.len() + data.len() > JSONL_CHUNK {
            self.flush_buf()?;
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buf()?;
        self.output.flush()
    }
}

#[cfg(test)]
#[tokio::test]
async fn write_zip_error_is_not_masked_by_producer_cancellation() {
    let dir = std::env::temp_dir().join(format!(
        "notarium-export-pipeline-{}",
        codec::new_prefixed_hex_id("t").unwrap()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let work = cap_std::fs::Dir::open_ambient_dir(&dir, cap_std::ambient_authority()).unwrap();
    let scratch = Arc::new(ScratchDirectory::create_in(&work, &dir).unwrap());
    let pool = Arc::new(tokio::sync::Semaphore::new(2));
    let cancel = Cancellation::default();
    let io = BlockingIo::Pool(&pool, &cancel);

    // 1. Writer hits LimitedFile::max (BudgetExceeded) and drops the command
    // channel while the producer is still trying to send entries. The pipeline
    // must surface BudgetExceeded instead of the producer's secondary Cancelled.
    let err = run_export_pipeline(&scratch, io, &cancel, 128, async |commands| {
        // Incompressible pseudo-random bytes so Deflate cannot shrink them below 128 B.
        let payload: Vec<u8> = (0..65_536_u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        for index in 0..8 {
            let slot = commands.reserve().await.map_err(|_| cancelled())?;
            let (tx, rx) = mpsc::channel(2);
            slot.send(ZipCommand::Blob(format!("note-{index}.md"), rx));
            for chunk in payload.chunks(16 * 1024) {
                tx.send(chunk.to_vec().into())
                    .await
                    .map_err(|_| cancelled())?;
            }
        }
        Ok(0)
    })
    .await
    .unwrap_err();
    assert!(
        matches!(
            &err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "expected BudgetExceeded from write_zip, got {err:?}"
    );

    // 2. When the caller cancels without a writer failure, surface Cancelled.
    let scratch2 = Arc::new(ScratchDirectory::create_in(&work, &dir).unwrap());
    let cancel2 = Cancellation::default();
    let io2 = BlockingIo::Pool(&pool, &cancel2);
    let err2 = run_export_pipeline(
        &scratch2,
        io2,
        &cancel2,
        MAX_EXPORT_BYTES,
        async |_commands| {
            cancel2.cancel();
            Err(cancelled())
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err2, PortError::Cancelled(_)),
        "expected Cancelled on caller cancellation, got {err2:?}"
    );

    // 3. Monitored export reconciliation: secondary monitor cancellation never
    // masks a terminal writer error, while real monitor invalidation wins over
    // secondary writer cancellation.
    let budget_err =
        || -> PortError { DomainError::validation(ValidationReason::BudgetExceeded).into() };
    let monitor_err = || -> PortError { DomainError::ResourceNotFound.into() };
    assert!(matches!(
        reconcile_monitored_export::<()>(Err(budget_err()), Err(cancelled())),
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
    assert!(matches!(
        reconcile_monitored_export::<()>(Err(cancelled()), Err(monitor_err())),
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        reconcile_monitored_export::<()>(Ok(()), Err(cancelled())),
        Err(PortError::Cancelled(_))
    ));
    drop(scratch);
    drop(scratch2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(test)]
#[tokio::test]
async fn cancelled_or_over_budget_export_writes_no_zip_eocd() {
    use std::io::Read;

    let has_sig = |bytes: &[u8], sig: &[u8; 4]| bytes.windows(4).any(|w| w == sig);
    let dir = std::env::temp_dir().join(format!(
        "notarium-export-eocd-{}",
        codec::new_prefixed_hex_id("t").unwrap()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let work = cap_std::fs::Dir::open_ambient_dir(&dir, cap_std::ambient_authority()).unwrap();
    let pool = Arc::new(tokio::sync::Semaphore::new(2));

    // 1. Over-budget export (`LimitedFile::max` exceeded) latches `aborted`
    //    inside `LimitedFile` and disarms `ZipWriter::drop` so no EOCD is written.
    let scratch_budget = Arc::new(ScratchDirectory::create_in(&work, &dir).unwrap());
    let cancel_budget = Cancellation::default();
    let io_budget = BlockingIo::Pool(&pool, &cancel_budget);
    let err = run_export_pipeline(
        &scratch_budget,
        io_budget,
        &cancel_budget,
        128,
        async |cmds| {
            let payload: Vec<u8> = (0..65_536_u32)
                .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
                .collect();
            let slot = cmds.reserve().await.map_err(|_| cancelled())?;
            let (tx, rx) = mpsc::channel(2);
            slot.send(ZipCommand::Blob("big.md".into(), rx));
            for chunk in payload.chunks(16 * 1024) {
                tx.send(chunk.to_vec().into())
                    .await
                    .map_err(|_| cancelled())?;
            }
            Ok(0)
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
    let mut budget_bytes = Vec::new();
    scratch_budget
        .open("export.zip")
        .unwrap()
        .read_to_end(&mut budget_bytes)
        .unwrap();
    assert!(budget_bytes.len() <= 128);
    assert!(
        !has_sig(&budget_bytes, b"PK\x05\x06"),
        "over-budget export must not emit ZIP EOCD"
    );

    // 2. Pre-finish cancellation inside `finish_zip` arms `aborted` before
    //    `ZipWriter` drops, leaving the file completely empty (zero EOCD/CD).
    let scratch_finish = Arc::new(ScratchDirectory::create_in(&work, &dir).unwrap());
    let aborted_finish = Arc::new(AtomicBool::new(false));
    let file_finish = scratch_finish.open_new("export.zip").unwrap();
    let zip_finish = Box::new(ZipWriter::new(std::io::BufWriter::with_capacity(
        256 * 1024,
        LimitedFile::new_abortable(file_finish, MAX_EXPORT_BYTES, Arc::clone(&aborted_finish)),
    )));
    let cancelled_finish = Cancellation::default();
    cancelled_finish.cancel();
    let err = finish_zip(zip_finish, &cancelled_finish, &aborted_finish).unwrap_err();
    assert!(matches!(err, PortError::Cancelled(_)));
    assert!(aborted_finish.load(Ordering::Acquire));
    let mut finish_bytes = Vec::new();
    scratch_finish
        .open("export.zip")
        .unwrap()
        .read_to_end(&mut finish_bytes)
        .unwrap();
    assert!(
        finish_bytes.is_empty(),
        "cancelled finish_zip must not flush EOCD/CD to disk (got {} bytes)",
        finish_bytes.len()
    );

    // 3. Mid-slice cancellation after starting a ZIP entry arms `aborted`
    //    before `state.zip` drops so neither Central Directory nor EOCD lands.
    let scratch_slice = Arc::new(ScratchDirectory::create_in(&work, &dir).unwrap());
    let aborted_slice = Arc::new(AtomicBool::new(false));
    let file_slice = scratch_slice.open_new("export.zip").unwrap();
    let zip_slice = Box::new(ZipWriter::new(std::io::BufWriter::with_capacity(
        256 * 1024,
        LimitedFile::new_abortable(file_slice, MAX_EXPORT_BYTES, Arc::clone(&aborted_slice)),
    )));
    let slice_cancel = Cancellation::default();
    let (_cmd_tx, mut cmd_rx) = mpsc::channel(1);
    let (body_tx, body_rx) = mpsc::channel(1);
    body_tx
        .try_send(Bytes::from_static(b"partial note"))
        .unwrap();
    let mut active_body = None;
    let slice_err = {
        let mut state = ZipWriterState {
            zip: zip_slice,
            pending_entries: VecDeque::new(),
            jsonl_buf: Vec::with_capacity(JSONL_CHUNK),
        };
        let _guard = AbortGuard::new(&aborted_slice);
        let outcome = write_zip_slice(
            &mut state,
            &mut cmd_rx,
            &mut active_body,
            NextZipItem::Command(ZipCommand::Blob("partial.md".into(), body_rx)),
            &slice_cancel,
        )
        .unwrap();
        assert!(matches!(outcome, SliceOutcome::Continue));
        slice_cancel.cancel();
        write_zip_slice(
            &mut state,
            &mut cmd_rx,
            &mut active_body,
            NextZipItem::Chunk(Bytes::from_static(b"more bytes")),
            &slice_cancel,
        )
        .unwrap_err()
    };
    assert!(matches!(slice_err, PortError::Cancelled(_)));
    assert!(aborted_slice.load(Ordering::Acquire));
    let mut slice_bytes = Vec::new();
    scratch_slice
        .open("export.zip")
        .unwrap()
        .read_to_end(&mut slice_bytes)
        .unwrap();
    assert!(!has_sig(&slice_bytes, b"PK\x05\x06"));
    assert!(!has_sig(&slice_bytes, b"PK\x01\x02"));

    drop(scratch_budget);
    drop(scratch_finish);
    drop(scratch_slice);
    let _ = std::fs::remove_dir_all(&dir);
}

fn reconcile_monitored_export<T>(
    written: Result<T, PortError>,
    monitored: Result<(), PortError>,
) -> Result<T, PortError> {
    match (written, monitored) {
        (Ok(stored), Ok(())) => Ok(stored),
        (Err(err), Err(PortError::Cancelled(_))) => Err(err),
        (_, Err(err)) => Err(err),
        (Err(err), Ok(())) => Err(err),
    }
}

#[cfg(test)]
#[test]
fn slow_jsonl_writes_observe_cancellation_between_chunks() {
    struct SlowSink {
        cancellation: Cancellation,
        bytes: usize,
    }
    impl Write for SlowSink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            assert!(data.len() <= JSONL_CHUNK);
            let written = data.len().min(4096);
            self.bytes += written;
            if self.bytes >= JSONL_CHUNK {
                self.cancellation.cancel();
            }
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    // Exercise both the direct-write path and a full buffer of JSON escapes.
    let mut scratch = Vec::with_capacity(JSONL_CHUNK);
    for text in ["x", "\u{1}"] {
        let cancellation = Cancellation::default();
        let mut sink = SlowSink {
            cancellation: cancellation.clone(),
            bytes: 0,
        };
        let body = text.repeat(ChatInputBody::MAX_ENTRY_BYTES);
        assert!(matches!(
            write_json_line(&mut sink, &mut scratch, &body, &cancellation),
            Err(PortError::Cancelled(_))
        ));
        assert!((JSONL_CHUNK..JSONL_CHUNK + 4096).contains(&sink.bytes));
    }
}

fn write_chat_header(
    output: &mut impl Write,
    jsonl_buf: &mut Vec<u8>,
    header: &ExportChatHeader,
    cancellation: &Cancellation,
) -> Result<usize, PortError> {
    #[derive(Serialize)]
    struct Line<'a> {
        header: &'a ExportChatHeader,
        #[serde(rename = "type")]
        record_type: &'static str,
        version: u8,
    }
    let line = Line {
        header,
        record_type: "thread",
        version: 1,
    };
    write_json_line(output, jsonl_buf, &line, cancellation)
}

fn write_chat_entry(
    output: &mut impl Write,
    jsonl_buf: &mut Vec<u8>,
    mut entry: ExportChatEntry,
    cancellation: &Cancellation,
) -> Result<usize, PortError> {
    #[derive(Serialize)]
    struct Entry<'a> {
        #[serde(rename = "type")]
        entry_type: &'static str,
        entry_seq: u64,
        parent_seq: Option<u64>,
        kind: &'a str,
        author: &'a str,
        seconds: i64,
        nanos: u32,
        body: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        compacts_through: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        interruption: Option<CompletionFinish>,
        #[serde(skip_serializing_if = "<[ProviderToolCall]>::is_empty")]
        tool_calls: &'a [ProviderToolCall],
    }
    // Both inline and CAS-backed model envelopes are decoded only here.
    let turn = match &mut entry.body {
        ExportChatBody::Redacted => None,
        ExportChatBody::Inline(text) => {
            let text = std::mem::take(text);
            Some(entry.decode_body(text)?)
        }
        ExportChatBody::Blob(_) => {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
    };
    let line = Entry {
        entry_type: "entry",
        entry_seq: entry.seq,
        parent_seq: entry.parent,
        kind: &entry.kind,
        author: entry.author.as_str(),
        seconds: entry.seconds,
        nanos: entry.nanos,
        body: turn.as_ref().map(|t| t.text.as_str()),
        tool_call_id: entry.tool_call_id.as_deref(),
        compacts_through: entry.compacts_through,
        interruption: turn.as_ref().and_then(|t| t.interruption),
        tool_calls: turn.as_ref().map_or(&[], |t| t.tool_calls.as_slice()),
    };
    write_json_line(output, jsonl_buf, &line, cancellation)
}

fn write_json_line(
    output: &mut impl Write,
    jsonl_buf: &mut Vec<u8>,
    line: &impl Serialize,
    cancellation: &Cancellation,
) -> Result<usize, PortError> {
    jsonl_buf.clear();
    let mut writer = BufferedJsonlWriter {
        output,
        buf: jsonl_buf,
        cancellation,
        written: 0,
    };
    let result = serde_json::to_writer(&mut writer, line)
        .map_err(io::Error::from)
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush_buf());
    let written = writer.written;
    jsonl_buf.clear();
    check_cancelled(cancellation)?;
    result.map(|()| written).map_err(zip_io)
}

type ExportZip = Box<ZipWriter<std::io::BufWriter<LimitedFile>>>;

const ZIP_SLICE_BYTES: usize = 256 * 1024;
const ZIP_SLICE_ITEMS: usize = 64;

struct ZipWriterState {
    zip: ExportZip,
    pending_entries: VecDeque<ExportChatEntry>,
    jsonl_buf: Vec<u8>,
}

enum NextZipItem {
    Command(ZipCommand),
    Chunk(Bytes),
    PendingEntries,
}

#[derive(Debug)]
enum SliceOutcome {
    Continue,
    Finish,
}

struct AbortGuard<'a>(Option<&'a AtomicBool>);

impl<'a> AbortGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        Self(Some(flag))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortGuard<'_> {
    fn drop(&mut self) {
        if let Some(flag) = self.0 {
            flag.store(true, Ordering::Release);
        }
    }
}

async fn run_export_pipeline<F>(
    scratch: &Arc<ScratchDirectory>,
    export_io: BlockingIo<'_>,
    export_cancel: &Cancellation,
    max_bytes: u64,
    produce: F,
) -> Result<u32, PortError>
where
    F: AsyncFnOnce(&mpsc::Sender<ZipCommand>) -> Result<u32, PortError>,
{
    let aborted = Arc::new(AtomicBool::new(false));
    let aborted_open = Arc::clone(&aborted);
    // Open `export.zip` before starting CAS transfers so open failures return
    // without touching blob storage.
    let zip = scratch
        .run(export_io, move |dir, cancel| {
            check_cancelled(cancel)?;
            let file = dir.open_new("export.zip")?;
            Ok(Box::new(ZipWriter::new(std::io::BufWriter::with_capacity(
                256 * 1024,
                LimitedFile::new_abortable(file, max_bytes, aborted_open),
            ))))
        })
        .await?;
    // All files share one command slot. The writer awaits channel receives on
    // the async task and runs only bounded non-blocking write slices on the
    // blocking pool so it never deadlocks with `stream_export_blob` on a
    // single-blocking-thread runtime or hoards permits across S3 latency.
    let (commands, mut commands_rx) = mpsc::channel(1);
    let writer = async {
        // Store only the file-owning writer state behind a mutex slot so
        // cancelled `BlockingIo` permit acquisition never drops
        // `ZipWriter`/`File` on the async thread.
        let state_slot = Arc::new(std::sync::Mutex::new(Some(ZipWriterState {
            zip,
            pending_entries: VecDeque::new(),
            jsonl_buf: Vec::with_capacity(JSONL_CHUNK),
        })));
        // Declared after `state_slot` so even an external future drop arms
        // `aborted` before `ZipWriter::drop` can touch disk.
        let _abort_on_drop = AbortGuard::new(&aborted);
        let mut active_body: Option<mpsc::Receiver<Bytes>> = None;
        let mut has_pending = false;
        let write_result: Result<(), PortError> = async {
            loop {
                check_cancelled(export_cancel)?;
                let next_item = if has_pending {
                    tokio::task::yield_now().await;
                    NextZipItem::PendingEntries
                } else if let Some(body) = active_body.as_mut() {
                    let received = tokio::select! {
                        biased;
                        () = export_cancel.cancelled() => return Err(cancelled()),
                        chunk = body.recv() => chunk,
                    };
                    match received {
                        Some(data) => NextZipItem::Chunk(data),
                        None => {
                            active_body = None;
                            continue;
                        }
                    }
                } else {
                    let received = tokio::select! {
                        biased;
                        () = export_cancel.cancelled() => return Err(cancelled()),
                        command = commands_rx.recv() => command,
                    };
                    match received {
                        Some(command) => NextZipItem::Command(command),
                        None => {
                            let slot = Arc::clone(&state_slot);
                            let aborted_finish = Arc::clone(&aborted);
                            return scratch
                                .run(export_io, move |_, cancel| {
                                    let Some(state) =
                                        slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                                    else {
                                        return Ok(());
                                    };
                                    finish_zip(state.zip, cancel, &aborted_finish)
                                })
                                .await;
                        }
                    }
                };
                let slot = Arc::clone(&state_slot);
                let aborted_slice = Arc::clone(&aborted);
                let mut rx = commands_rx;
                let mut body = active_body;
                let (next_rx, next_body, next_pending, done) = scratch
                    .run(export_io, move |_, cancel| {
                        let Some(mut state) = slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                        else {
                            return Err(cancelled());
                        };
                        // Declared after `state` so on any error or panic it
                        // arms `aborted` before `state.zip` drops.
                        let mut slice_abort = AbortGuard::new(&aborted_slice);
                        match write_zip_slice(&mut state, &mut rx, &mut body, next_item, cancel)? {
                            SliceOutcome::Continue => {
                                slice_abort.disarm();
                                let pending = !state.pending_entries.is_empty();
                                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
                                Ok((rx, body, pending, false))
                            }
                            SliceOutcome::Finish => {
                                finish_zip(state.zip, cancel, &aborted_slice)?;
                                slice_abort.disarm();
                                Ok((rx, body, false, true))
                            }
                        }
                    })
                    .await?;
                commands_rx = next_rx;
                active_body = next_body;
                has_pending = next_pending;
                if done {
                    return Ok(());
                }
            }
        }
        .await;
        // On cancellation or early error, disarm `ZipWriter::drop` disk I/O
        // and drop the file handle on a blocking thread before returning to
        // `with_scratch` so the async reactor never blocks on `close()` or
        // Central Directory finalization.
        if state_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            aborted.store(true, Ordering::Release);
            let uncancelled = Cancellation::default();
            let cleanup_io = match export_io {
                BlockingIo::Pool(pool, _) => BlockingIo::Pool(pool, &uncancelled),
                BlockingIo::Upload(permit, _) => BlockingIo::Upload(permit, &uncancelled),
            };
            let slot = Arc::clone(&state_slot);
            let _ = scratch
                .run(cleanup_io, move |_, _| {
                    drop(slot.lock().unwrap_or_else(|e| e.into_inner()).take());
                    Ok(())
                })
                .await;
        }
        write_result
    };
    let producer = async {
        let result = tokio::select! {
            biased;
            () = export_cancel.cancelled() => Err(cancelled()),
            () = commands.closed() => Err(cancelled()),
            result = produce(&commands) => result,
        };
        if result.is_err() {
            export_cancel.cancel();
        }
        drop(commands);
        result
    };
    // Unconditionally join the writer before exiting `with_scratch` so its
    // file handle and scratch Arc are released before directory removal.
    // Prefer a real terminal writer failure over a secondary producer
    // Cancelled caused by the writer dropping the command channel.
    let (produced, written) = tokio::join!(producer, writer);
    match (produced, written) {
        (Ok(mask), Ok(())) => Ok(mask),
        (Err(PortError::Cancelled(_)), Err(err)) => Err(err),
        (Err(err), _) | (Ok(_), Err(err)) => Err(err),
    }
}

fn write_zip_slice(
    state: &mut ZipWriterState,
    commands: &mut mpsc::Receiver<ZipCommand>,
    active_body: &mut Option<mpsc::Receiver<Bytes>>,
    first: NextZipItem,
    cancellation: &Cancellation,
) -> Result<SliceOutcome, PortError> {
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .large_file(true);
    let mut first_command = None;
    let mut first_chunk = None;
    match first {
        NextZipItem::Command(cmd) => first_command = Some(cmd),
        NextZipItem::Chunk(chunk) => first_chunk = Some(chunk),
        NextZipItem::PendingEntries => {}
    }
    let mut written_bytes = 0usize;
    let mut items = 0usize;
    while written_bytes < ZIP_SLICE_BYTES && items < ZIP_SLICE_ITEMS {
        check_cancelled(cancellation)?;
        if let Some(entry) = state.pending_entries.pop_front() {
            written_bytes += write_chat_entry(
                state.zip.as_mut(),
                &mut state.jsonl_buf,
                entry,
                cancellation,
            )?;
            items += 1;
            continue;
        }
        if let Some(body) = active_body.as_mut() {
            let chunk = match first_chunk.take() {
                Some(data) => Ok(data),
                None => body.try_recv(),
            };
            match chunk {
                Ok(data) => {
                    state.zip.write_all(&data).map_err(zip_io)?;
                    written_bytes += data.len();
                    items += 1;
                }
                Err(mpsc::error::TryRecvError::Empty) => {
                    return Ok(SliceOutcome::Continue);
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    *active_body = None;
                }
            }
            continue;
        }
        let command = match first_command.take() {
            Some(cmd) => Ok(cmd),
            None => commands.try_recv(),
        };
        match command {
            Ok(ZipCommand::Blob(path, body)) => {
                state.zip.start_file(path, options).map_err(zip_error)?;
                items += 1;
                *active_body = Some(body);
            }
            Ok(ZipCommand::Chat(path, header)) => {
                state.zip.start_file(path, options).map_err(zip_error)?;
                written_bytes += write_chat_header(
                    state.zip.as_mut(),
                    &mut state.jsonl_buf,
                    &header,
                    cancellation,
                )?;
                items += 1;
            }
            Ok(ZipCommand::Entries(entries)) => {
                state.pending_entries.extend(entries);
            }
            Err(mpsc::error::TryRecvError::Empty) => {
                return Ok(SliceOutcome::Continue);
            }
            Err(mpsc::error::TryRecvError::Disconnected) => {
                return Ok(SliceOutcome::Finish);
            }
        }
    }
    Ok(SliceOutcome::Continue)
}

fn finish_zip(
    zip: ExportZip,
    cancellation: &Cancellation,
    aborted: &AtomicBool,
) -> Result<(), PortError> {
    // Declared inside the body so it drops before parameter `zip` on any early
    // error or panic, disarming `ZipWriter::drop` disk I/O.
    let mut guard = AbortGuard::new(aborted);
    check_cancelled(cancellation)?;
    let file = zip
        .finish()
        .map_err(zip_error)?
        .into_inner()
        .map_err(|err| zip_io(err.into_error()))?
        .file;
    guard.disarm();
    file.sync_all().map_err(zip_io)
}

pub(crate) struct LimitedFile {
    pub(crate) file: File,
    max: u64,
    position: u64,
    aborted: Arc<AtomicBool>,
}

impl LimitedFile {
    pub(crate) fn new(file: File, max: u64) -> Self {
        Self::new_abortable(file, max, Arc::new(AtomicBool::new(false)))
    }

    pub(crate) fn new_abortable(file: File, max: u64, aborted: Arc<AtomicBool>) -> Self {
        Self {
            file,
            max,
            position: 0,
            aborted,
        }
    }
}

impl Write for LimitedFile {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.aborted.load(Ordering::Acquire) {
            return Err(io::Error::other("archive export aborted"));
        }
        let remaining = self.max.saturating_sub(self.position);
        if data.len() as u64 > remaining {
            self.aborted.store(true, Ordering::Release);
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "archive size ceiling",
            ));
        }
        match self.file.write(data) {
            Ok(written) => {
                self.position += written as u64;
                Ok(written)
            }
            Err(err) => {
                if err.kind() != io::ErrorKind::Interrupted {
                    self.aborted.store(true, Ordering::Release);
                }
                Err(err)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.aborted.load(Ordering::Acquire) {
            return Err(io::Error::other("archive export aborted"));
        }
        self.file.flush().inspect_err(|err| {
            if err.kind() != io::ErrorKind::Interrupted {
                self.aborted.store(true, Ordering::Release);
            }
        })
    }
}

impl Seek for LimitedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if self.aborted.load(Ordering::Acquire) {
            return Err(io::Error::other("archive export aborted"));
        }
        match self.file.seek(pos) {
            Ok(position) => {
                self.position = position;
                Ok(position)
            }
            Err(err) => {
                if err.kind() != io::ErrorKind::Interrupted {
                    self.aborted.store(true, Ordering::Release);
                }
                Err(err)
            }
        }
    }
}

fn cancelled() -> PortError {
    codec::cancelled_not_committed("archive_export_cancelled", "archive export cancelled")
}

fn invalid_utf8() -> PortError {
    DomainError::validation(ValidationReason::InvalidUtf8).into()
}

pub(crate) fn zip_error(error: zip::result::ZipError) -> PortError {
    match error {
        zip::result::ZipError::Io(err) => zip_io(err),
        _ => codec::internal_not_committed("archive_zip_write", error.to_string()),
    }
}

pub(crate) fn zip_io(error: io::Error) -> PortError {
    if error.kind() == io::ErrorKind::FileTooLarge {
        return DomainError::validation(ValidationReason::BudgetExceeded).into();
    }
    codec::internal_not_committed("archive_zip_io", error.kind().to_string())
}
