use std::{
    fs::File,
    io::{self, BufWriter, Seek, SeekFrom, Write},
    sync::Arc,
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

use crate::{ArchiveJobs, JobExecution, import::check_cancelled, worker::command_budget};

const MAX_EXPORT_BYTES: u64 = 32 * 1024 * 1024 * 1024;

struct ZipEntry {
    path: String,
    header: Option<Arc<ExportChatHeader>>,
    body: mpsc::Receiver<Bytes>,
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
            .store
            .capture_archive_export(&manifest, job.claim())
            .await?;
        let source = ExportSource {
            hold: cut.hold_id.clone(),
            scope: cut.scope.clone(),
            generation: cut.generation,
        };
        let entries = std::mem::take(&mut cut.entries);
        let files = entries.len() as u64;
        let monitor = async {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                self.store
                    .check_export_generation(
                        &command_budget(job.cancellation())?,
                        job.scope(),
                        source.generation,
                    )
                    .await?;
            }
        };
        let result = tokio::select! {
            object = self.write_export(job, &ctx.budget, &source, entries, files) => object,
            failed = monitor => failed,
        };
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

    async fn write_export(
        &self,
        job: &JobExecution,
        budget: &CallBudget,
        source: &ExportSource,
        entries: Vec<ExportEntry>,
        files: u64,
    ) -> Result<StoredExport, PortError> {
        let scratch = self.artifacts.scratch()?;
        let file = scratch.open_new("export.zip")?;
        // Start the CAS transfer budget only once the ZIP worker can drain the
        // bounded body channel. Cancellation in the blocking queue drops ready.
        let (ready, started) = tokio::sync::oneshot::channel();
        let writer = job.blocking(move |cancel| {
            let (commands, receiver) = mpsc::channel(1);
            ready.send(commands).map_err(|_| cancelled())?;
            write_zip(file, receiver, cancel)
        });
        let producer = async {
            let commands = started.await.map_err(|_| cancelled())?;
            let mut chat_taint_mask = 0;
            for (index, entry) in entries.into_iter().enumerate() {
                if index % 128 == 0 {
                    job.authorize().await?;
                }
                check_cancelled(job.cancellation())?;
                let begin = async |header| {
                    let (out, body) = mpsc::channel(2);
                    commands
                        .send(ZipEntry {
                            path: entry.path,
                            header,
                            body,
                        })
                        .await
                        .map_err(|_| cancelled())?;
                    Ok::<_, PortError>(out)
                };
                match entry.data {
                    ExportData::Blob(digest) => {
                        let out = begin(None).await?;
                        self.store
                            .stream_export_blob(budget, &source.hold, job.scope(), digest, &out)
                            .await?;
                    }
                    ExportData::Chat(chat) => {
                        chat_taint_mask |= chat.header.page_taint_mask(&chat.entries);
                        let out = begin(Some(Arc::new(chat.header))).await?;
                        self.export_chat_entries(budget, source, chat.entries, &out)
                            .await?;
                    }
                    ExportData::PagedChat(header, chat) => {
                        let header = Arc::new(header);
                        let out = begin(Some(header.clone())).await?;
                        let mut after = 0;
                        loop {
                            let page = chat.page(&self.store, budget, after).await?;
                            chat_taint_mask |= header.page_taint_mask(&page);
                            let Some(last) = page.last() else { break };
                            after = last.seq;
                            self.export_chat_entries(budget, source, page, &out).await?;
                        }
                    }
                }
                job.report_progress(index as u64 + 1, Some(files));
            }
            Ok::<_, PortError>(chat_taint_mask)
        };
        let (produced, written) = tokio::join!(producer, writer);
        written?;
        let chat_taint_mask = produced?;
        let object = self
            .seal_attempt(
                job,
                &scratch,
                "export.zip",
                ArchiveObjectKind::Export,
                MAX_EXPORT_BYTES,
            )
            .await?;
        Ok(StoredExport {
            object,
            chat_taint_mask,
        })
    }

    async fn export_chat_entries(
        &self,
        budget: &CallBudget,
        source: &ExportSource,
        entries: Vec<ExportChatEntry>,
        output: &mpsc::Sender<Bytes>,
    ) -> Result<(), PortError> {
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
        for entry in entries {
            check_cancelled(&budget.cancellation)?;
            let turn = match &entry.body {
                ExportChatBody::Redacted => None,
                ExportChatBody::Inline(text) => Some(entry.decode_body(text.clone())?),
                ExportChatBody::Blob(digest) => {
                    let text = self.export_chat_blob(budget, source, *digest).await?;
                    Some(entry.decode_body(text)?)
                }
            };
            let mut line = json(&Entry {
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
            })?;
            line.push(b'\n');
            send(output, Bytes::from(line), &budget.cancellation).await?;
        }
        Ok(())
    }

    // Model turns can store a JSON envelope in either carrier. Verify and
    // decode one bounded entry at a time, never an entire thread.
    async fn export_chat_blob(
        &self,
        budget: &CallBudget,
        source: &ExportSource,
        digest: ContentDigest,
    ) -> Result<String, PortError> {
        let (raw, mut chunks) = mpsc::channel(2);
        let read = async {
            let result = self
                .store
                .stream_export_blob(budget, &source.hold, &source.scope, digest, &raw)
                .await;
            drop(raw);
            result
        };
        let collect = async move {
            let mut bytes = Vec::new();
            while let Some(chunk) = chunks.recv().await {
                if chunk.len() > ChatInputBody::MAX_ENTRY_BYTES - bytes.len() {
                    return Err(PortError::from(DomainError::validation(
                        ValidationReason::BudgetExceeded,
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
            String::from_utf8(bytes).map_err(|_| invalid_utf8())
        };
        let (read, collected) = tokio::join!(read, collect);
        let text = collected?;
        read?;
        Ok(text)
    }
}

const HEADER_CHUNK: usize = 64 * 1024;

// BufWriter batches individual JSON escapes. Limit direct writes too, since
// a long run without escapes bypasses the buffer.
struct HeaderWriter<'a, W> {
    output: &'a mut W,
    cancellation: &'a Cancellation,
}

impl<W: Write> Write for HeaderWriter<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.cancellation.is_cancelled() {
            return Err(io::Error::other("archive export cancelled"));
        }
        self.output.write(&data[..data.len().min(HEADER_CHUNK)])
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
#[test]
fn direct_header_writes_observe_cancellation_between_chunks() {
    let cancellation = Cancellation::default();
    let mut output = Vec::new();
    let mut writer = HeaderWriter {
        output: &mut output,
        cancellation: &cancellation,
    };
    let title = vec![b'x'; 2 * HEADER_CHUNK];
    assert_eq!(writer.write(&title).unwrap(), HEADER_CHUNK);
    cancellation.cancel();
    assert!(writer.write_all(&title[HEADER_CHUNK..]).is_err());
    assert_eq!(output.len(), HEADER_CHUNK);
}

fn write_chat_header(
    output: &mut impl Write,
    header: &ExportChatHeader,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    #[derive(Serialize)]
    struct Line<'a> {
        header: &'a ExportChatHeader,
        #[serde(rename = "type")]
        record_type: &'static str,
        version: u8,
    }
    let mut writer = BufWriter::with_capacity(
        HEADER_CHUNK,
        HeaderWriter {
            output,
            cancellation,
        },
    );
    let line = Line {
        header,
        record_type: "thread",
        version: 1,
    };
    let result = serde_json::to_writer(&mut writer, &line)
        .map_err(io::Error::from)
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.into_inner().map_err(|e| e.into_error()));
    check_cancelled(cancellation)?;
    result.map(|_| ()).map_err(zip_io)
}

fn write_zip(
    file: File,
    mut commands: mpsc::Receiver<ZipEntry>,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    let mut zip = ZipWriter::new(LimitedFile::new(file, MAX_EXPORT_BYTES));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .large_file(true);
    while let Some(mut entry) = commands.blocking_recv() {
        check_cancelled(cancellation)?;
        zip.start_file(entry.path, options).map_err(zip_error)?;
        if let Some(header) = entry.header {
            write_chat_header(&mut zip, &header, cancellation)?;
        }
        while let Some(data) = entry.body.blocking_recv() {
            check_cancelled(cancellation)?;
            zip.write_all(&data).map_err(zip_io)?;
        }
    }
    check_cancelled(cancellation)?;
    zip.finish()
        .map_err(zip_error)?
        .file
        .sync_all()
        .map_err(zip_io)
}

pub(crate) struct LimitedFile {
    pub(crate) file: File,
    max: u64,
    position: u64,
}

impl LimitedFile {
    pub(crate) fn new(file: File, max: u64) -> Self {
        Self {
            file,
            max,
            position: 0,
        }
    }
}

impl Write for LimitedFile {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let remaining = self.max.saturating_sub(self.position);
        if data.len() as u64 > remaining {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "archive size ceiling",
            ));
        }
        let written = self.file.write(data)?;
        self.position += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for LimitedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let position = self.file.seek(pos)?;
        self.position = position;
        Ok(position)
    }
}

fn json(value: &impl Serialize) -> Result<Vec<u8>, PortError> {
    serde_json::to_vec(value)
        .map_err(|e| codec::internal_not_committed("export_chat_json", e.to_string()))
}

async fn send(
    output: &mpsc::Sender<Bytes>,
    data: Bytes,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(cancelled()),
        result = output.send(data) => result.map_err(|_| cancelled()),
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
