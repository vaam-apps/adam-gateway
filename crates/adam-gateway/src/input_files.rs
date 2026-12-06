//! The files of a call, resolved toward the provider (ADR-AG-0009, amended by the owner's rows 667, 668, 669 and 670).
//!
//! A person's message names a file by id: `{"type": "input_file", "file_id": ...}` or `{"type": "input_image", "file_id": ...}`.
//! The response store keeps the id. This module runs **after** it has, at the render toward the provider, and replaces each
//! part with what that provider reads:
//!
//! | The provider's `files` | An `input_file` | An `input_image` with a `file_id` |
//! |---|---|---|
//! | absent | untouched: the call is as it was before this module | untouched |
//! | `native` | checked, then passed with its bytes as a base64 `data:` URL (the Responses wire only) | a base64 `data:` URL |
//! | `extract` | its text, marked as data, as an `input_text` | a base64 `data:` URL |
//! | `refuse` | refused (`input_file_unsupported`) | a base64 `data:` URL |
//!
//! An image whose format the provider does not take is converted to PNG first ([`crate::image_convert`]), whether it came by id
//! or as a base64 `data:` URL.
//!
//! **What a call carries** (row 668). The newest turn's files come first (the files of the last `user` message and what follows
//! it), then earlier ones, newest first, up to [`MAX_FILES_PER_CALL`] files and [`MAX_BYTES_PER_CALL`] bytes. A file left out is
//! named in a marked line, `[file <h16> "<name>" <type>: sent earlier, not resent]`, so the model knows it exists. Only a part
//! that names a `file_id` counts: an inline file is already in the body, which the body limit bounds.
//!
//! **What a replica holds.** The bytes in flight are counted against a budget of [`BUDGET_BYTES`] (256 MiB). A call that cannot
//! get its share in [`BUDGET_WAIT`] is refused with `file_budget_busy` (503, retryable). The share is held by the returned
//! [`Held`] until the caller drops it, once the upstream request has been sent.
//!
//! Nothing here logs an id, a name, bytes or text: only the kind, the size and the outcome.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use crate::document::{
    DocumentError, DocumentKind, DocumentLimits, DocumentText, DocumentTextOut, PlainText,
};
use crate::file_source::{FileSource, StoredFile};
use crate::file_source_s3::FileId;
use crate::files::{
    CheckedFile, FileRefusal, MAX_FILE_BYTES, TypeProblem, Unsupported, check_input_file,
    check_stored_file, filename, marked_text, present, safe_name,
};
use crate::identity::Caller;
use crate::image_convert::{ConvertError, Converter, ImageFormats, ImageKind};

/// The most files a call carries.
pub const MAX_FILES_PER_CALL: usize = 10;
/// The most bytes of files a call carries: 100 MiB.
pub const MAX_BYTES_PER_CALL: usize = 100 * 1024 * 1024;
/// The bytes of resolved files a replica holds for calls in flight: 256 MiB.
pub const BUDGET_BYTES: usize = 256 * 1024 * 1024;
/// How long a call waits for its share of the budget.
pub const BUDGET_WAIT: Duration = Duration::from_secs(5);
/// The budget's unit: a permit is a KiB.
const UNIT: usize = 1024;
/// The longest base64 text of an image of [`MAX_FILE_BYTES`].
const MAX_IMAGE_BASE64: usize = MAX_FILE_BYTES.div_ceil(3) * 4;

/// What a provider does with a person's files (`providers[].files`). Closed: a new mode must fail to compile where it is matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FilesMode {
    /// The provider reads the file itself: it gets the bytes as a `data:` URL in an `input_file`. The Responses wire only.
    Native,
    /// The gateway reads the file and sends its text, marked as data, as an `input_text`.
    Extract,
    /// The provider's route reads no file: an `input_file` is refused. Images are still resolved.
    Refuse,
}

/// What one provider does with files and images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderFiles {
    /// What it does with an `input_file`.
    pub mode: FilesMode,
    /// The image formats it takes; any other is converted to PNG.
    pub images: ImageFormats,
}

/// Reads the text of a checked file: a PDF through the PDF adapter, any other kind as UTF-8 text.
#[derive(Debug)]
pub struct StandardReader<P> {
    pdf: P,
}

impl<P: DocumentText> StandardReader<P> {
    /// A reader that sends PDFs to `pdf`.
    pub fn new(pdf: P) -> Self {
        StandardReader { pdf }
    }
}

#[async_trait]
impl<P: DocumentText> DocumentText for StandardReader<P> {
    async fn text(
        &self,
        kind: DocumentKind,
        bytes: Bytes,
        limits: &DocumentLimits,
    ) -> Result<DocumentTextOut, DocumentError> {
        match kind {
            DocumentKind::Pdf => self.pdf.text(kind, bytes, limits).await,
            DocumentKind::PlainText
            | DocumentKind::Markdown
            | DocumentKind::Csv
            | DocumentKind::Json => PlainText.text(kind, bytes, limits).await,
        }
    }
}

/// A share of the replica's budget. It is given back when this is dropped.
#[derive(Debug)]
struct Share {
    budget: Arc<Semaphore>,
    units: usize,
}

impl Share {
    /// Keep only `units`, giving the rest back.
    fn shrink_to(&mut self, units: usize) {
        if units < self.units {
            self.budget.add_permits(self.units - units);
            self.units = units;
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.budget.add_permits(self.units);
    }
}

/// The bytes a call holds against the replica's budget. Drop it once the upstream request has been sent.
#[derive(Debug, Default)]
pub struct Held(Vec<Share>);

/// The files of a call, resolved. One per gateway.
pub struct Files {
    providers: HashMap<String, ProviderFiles>,
    source: Option<Arc<dyn FileSource>>,
    reader: Arc<dyn DocumentText>,
    limits: DocumentLimits,
    budget: Arc<Semaphore>,
    budget_wait: Duration,
    converter: Converter,
    max_files: usize,
    max_bytes: usize,
}

impl std::fmt::Debug for Files {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Files")
            .field("providers", &self.providers)
            .field("has_store", &self.source.is_some())
            .finish_non_exhaustive()
    }
}

/// A part to replace, and where it is.
struct Slot {
    item: usize,
    part: usize,
    is_image: bool,
    id: Option<(String, FileId)>,
}

impl Files {
    /// The files of these providers (by the provider's id), read from `source` (`None`: the gateway reads no file id) and,
    /// for text, through `reader`.
    pub fn new(
        providers: HashMap<String, ProviderFiles>,
        source: Option<Arc<dyn FileSource>>,
        reader: Arc<dyn DocumentText>,
    ) -> Self {
        Files {
            providers,
            source,
            reader,
            limits: DocumentLimits::default(),
            budget: Arc::new(Semaphore::new(BUDGET_BYTES / UNIT)),
            budget_wait: BUDGET_WAIT,
            converter: Converter::default(),
            max_files: MAX_FILES_PER_CALL,
            max_bytes: MAX_BYTES_PER_CALL,
        }
    }

    /// At most `files` files and `bytes` bytes a call, instead of the owner's 10 and 100 MiB (row 668), for a test.
    #[must_use]
    pub fn with_call_limits(mut self, files: usize, bytes: usize) -> Self {
        self.max_files = files;
        self.max_bytes = bytes;
        self
    }

    /// A budget of `bytes` and a wait of `wait`, for a test.
    #[must_use]
    pub fn with_budget(mut self, bytes: usize, wait: Duration) -> Self {
        self.budget = Arc::new(Semaphore::new(bytes / UNIT));
        self.budget_wait = wait;
        self
    }

    /// What `provider` does with files, or `None` when its `files` is absent (its calls are not touched).
    #[must_use]
    pub fn of(&self, provider: &str) -> Option<ProviderFiles> {
        self.providers.get(provider).copied()
    }

    /// The bytes the budget has free now.
    #[must_use]
    pub fn free_bytes(&self) -> usize {
        self.budget.available_permits() * UNIT
    }

    /// Resolve the files of `request` (a Responses create body) for `caller`, toward `provider`. A provider with no `files` is
    /// not touched. On success, hold the returned [`Held`] until the upstream request has been sent.
    ///
    /// # Errors
    /// [`FileRefusal`]: the call is refused and nothing is sent.
    pub async fn resolve(
        &self,
        provider: &str,
        caller: &Caller,
        request: &mut Map<String, Value>,
    ) -> Result<Held, FileRefusal> {
        let Some(settings) = self.of(provider) else {
            return Ok(Held::default());
        };
        let slots = scan(request, settings.mode)?;
        if slots.is_empty() {
            return Ok(Held::default());
        }
        let mut held = Held::default();
        let mut replaced: Vec<(usize, usize, Value)> = Vec::new();

        // The parts that carry their bytes need no store.
        for slot in slots.iter().filter(|slot| slot.id.is_none()) {
            let part = part_at(request, slot);
            let new = self.inline(part, slot.is_image, settings).await?;
            if let Some(new) = new {
                replaced.push((slot.item, slot.part, new));
            }
        }

        // The parts that name a file: the order, the cut and the reads.
        let named: Vec<&Slot> = slots.iter().filter(|slot| slot.id.is_some()).collect();
        if !named.is_empty() {
            let source = self
                .source
                .as_deref()
                .ok_or(FileRefusal::Unsupported(Unsupported::FileId))?;
            let newest = newest_turn(request);
            let order = priority(&named, newest);
            let (fetch, left_out) = order.split_at(order.len().min(self.max_files));
            let fetched = self.fetch_all(source, caller, fetch).await?;
            let mut total = 0usize;
            for (slot, (file, share)) in fetch.iter().zip(fetched) {
                let part = part_at(request, slot);
                let size = file.bytes.len();
                if total + size > self.max_bytes {
                    let kind = plain_type(&file);
                    replaced.push((slot.item, slot.part, not_resent(slot, part, &kind)));
                    drop(share);
                    continue;
                }
                total += size;
                let new = self.named(slot, part, file, settings).await?;
                replaced.push((slot.item, slot.part, new));
                held.0.push(share);
            }
            for slot in left_out {
                let part = part_at(request, slot);
                replaced.push((slot.item, slot.part, not_resent(slot, part, "unknown")));
            }
        }

        let Some(Value::Array(items)) = request.get_mut("input") else {
            return Ok(held);
        };
        for (item, part, new) in replaced {
            if let Some(Value::Array(content)) =
                items.get_mut(item).and_then(|i| i.get_mut("content"))
                && let Some(slot) = content.get_mut(part)
            {
                *slot = new;
            }
        }
        Ok(held)
    }

    /// Read the files of `slots`, all at once, each holding its share of the budget while it is read.
    async fn fetch_all(
        &self,
        source: &dyn FileSource,
        caller: &Caller,
        slots: &[&Slot],
    ) -> Result<Vec<(StoredFile, Share)>, FileRefusal> {
        let reads = slots.iter().map(|slot| async move {
            let (raw, _) = slot.id.as_ref().ok_or(FileRefusal::NotFound)?;
            let mut share = self.reserve(MAX_FILE_BYTES).await?;
            let file = source
                .fetch(caller, raw, MAX_FILE_BYTES)
                .await
                .map_err(FileRefusal::from)?;
            share.shrink_to(file.bytes.len().div_ceil(UNIT));
            Ok::<_, FileRefusal>((file, share))
        });
        futures_util::future::join_all(reads)
            .await
            .into_iter()
            .collect()
    }

    /// A share of `bytes` of the budget, or [`FileRefusal::BudgetBusy`] after the wait.
    async fn reserve(&self, bytes: usize) -> Result<Share, FileRefusal> {
        let units = bytes.div_ceil(UNIT);
        let want = u32::try_from(units).map_err(|_| FileRefusal::BudgetBusy)?;
        let permit = tokio::time::timeout(
            self.budget_wait,
            Arc::clone(&self.budget).acquire_many_owned(want),
        )
        .await
        .map_err(|_| FileRefusal::BudgetBusy)?
        .map_err(|_| FileRefusal::BudgetBusy)?;
        // The share gives the permits back itself, and can give back part of them early.
        permit.forget();
        Ok(Share {
            budget: Arc::clone(&self.budget),
            units,
        })
    }

    /// A part that carries its bytes (or an image by URL): checked, and converted or made text as the provider needs.
    async fn inline(
        &self,
        part: &Value,
        is_image: bool,
        settings: ProviderFiles,
    ) -> Result<Option<Value>, FileRefusal> {
        if is_image {
            return self.inline_image(part, settings.images).await;
        }
        let file = check_input_file(part)?;
        match settings.mode {
            // Checked, then passed as it came.
            FilesMode::Native => Ok(None),
            FilesMode::Extract => Ok(Some(self.text_part(&file).await?)),
            FilesMode::Refuse => Err(FileRefusal::Unsupported(Unsupported::Refused)),
        }
    }

    /// An `input_image` with an `image_url`: a base64 `data:` URL of a format the provider does not take becomes a PNG.
    async fn inline_image(
        &self,
        part: &Value,
        accepted: ImageFormats,
    ) -> Result<Option<Value>, FileRefusal> {
        let Some(url) = part.get("image_url").and_then(Value::as_str) else {
            return Ok(None);
        };
        let Some((header, payload)) = url.strip_prefix("data:").and_then(|r| r.split_once(','))
        else {
            return Ok(None);
        };
        let Some(declared) = header
            .strip_suffix(";base64")
            .and_then(ImageKind::from_media_type)
        else {
            return Ok(None);
        };
        // A format the provider takes is passed as it came, undecoded.
        if accepted.takes(declared) {
            return Ok(None);
        }
        if payload.len() > MAX_IMAGE_BASE64 {
            return Err(FileRefusal::TooLarge);
        }
        let bytes = Bytes::from(
            STANDARD
                .decode(payload)
                .map_err(|_| FileRefusal::Unreadable)?,
        );
        let kind =
            ImageKind::sniff(&bytes).ok_or(FileRefusal::TypeNotAllowed(TypeProblem::NotImage))?;
        let converted = self.convert(bytes, kind, accepted).await?;
        let mut new = part.clone();
        new["image_url"] = Value::String(data_url(converted.kind.media_type(), &converted.bytes));
        Ok(Some(new))
    }

    /// A file read from the store: checked, then passed (`native`), made text (`extract`), or an image made inline.
    async fn named(
        &self,
        slot: &Slot,
        part: &Value,
        file: StoredFile,
        settings: ProviderFiles,
    ) -> Result<Value, FileRefusal> {
        if slot.is_image {
            if file.bytes.len() > MAX_FILE_BYTES {
                return Err(FileRefusal::TooLarge);
            }
            let kind = ImageKind::sniff(&file.bytes)
                .ok_or(FileRefusal::TypeNotAllowed(TypeProblem::NotImage))?;
            let converted = self.convert(file.bytes, kind, settings.images).await?;
            log(converted.kind.media_type(), converted.bytes.len(), "image");
            let mut new = part.clone();
            if let Value::Object(map) = &mut new {
                map.remove("file_id");
                map.insert(
                    "image_url".to_owned(),
                    Value::String(data_url(converted.kind.media_type(), &converted.bytes)),
                );
            }
            return Ok(new);
        }
        let checked = check_stored_file(&file, filename(part))?;
        match settings.mode {
            FilesMode::Native => {
                log(checked.kind.label(), checked.bytes.len(), "native");
                Ok(json!({
                    "type": "input_file",
                    "filename": checked.name,
                    "file_data": data_url(checked.kind.media_type(), &checked.bytes),
                }))
            }
            FilesMode::Extract => self.text_part(&checked).await,
            FilesMode::Refuse => Err(FileRefusal::Unsupported(Unsupported::Refused)),
        }
    }

    async fn text_part(&self, file: &CheckedFile) -> Result<Value, FileRefusal> {
        let out = self
            .reader
            .text(file.kind, file.bytes.clone(), &self.limits)
            .await
            .map_err(FileRefusal::from);
        log(
            file.kind.label(),
            file.bytes.len(),
            if out.is_ok() { "text" } else { "refused" },
        );
        Ok(json!({"type": "input_text", "text": marked_text(file, &out?)}))
    }

    async fn convert(
        &self,
        bytes: Bytes,
        kind: ImageKind,
        accepted: ImageFormats,
    ) -> Result<crate::image_convert::Converted, FileRefusal> {
        self.converter
            .to_accepted(bytes, kind, accepted)
            .await
            .map_err(|error| match error {
                ConvertError::Unreadable => FileRefusal::Unreadable,
                ConvertError::TooManyPixels => FileRefusal::TooManyPixels,
                ConvertError::TimedOut => FileRefusal::Unreadable,
                ConvertError::Busy => FileRefusal::BudgetBusy,
            })
    }
}

fn log(kind: &str, bytes: usize, outcome: &str) {
    tracing::debug!(
        kind,
        file_bytes = bytes,
        file_outcome = outcome,
        "an input file was resolved"
    );
}

fn data_url(media_type: &str, bytes: &[u8]) -> String {
    format!("data:{media_type};base64,{}", STANDARD.encode(bytes))
}

fn plain_type(file: &StoredFile) -> String {
    let media = file.media_type.split(';').next().unwrap_or_default().trim();
    if media.is_empty() {
        "unknown".to_owned()
    } else {
        media.to_ascii_lowercase()
    }
}

/// The marked line that stands for a file this call does not carry.
fn not_resent(slot: &Slot, part: &Value, media_type: &str) -> Value {
    let fence = slot
        .id
        .as_ref()
        .map_or("0000000000000000", |(_, id)| &id.sha256()[..16]);
    let name = safe_name(filename(part));
    json!({
        "type": "input_text",
        "text": format!("[file {fence} \"{name}\" {media_type}: sent earlier, not resent]"),
    })
}

fn part_at<'a>(request: &'a Map<String, Value>, slot: &Slot) -> &'a Value {
    static NULL: Value = Value::Null;
    request
        .get("input")
        .and_then(Value::as_array)
        .and_then(|items| items.get(slot.item))
        .and_then(|item| item.get("content"))
        .and_then(Value::as_array)
        .and_then(|content| content.get(slot.part))
        .unwrap_or(&NULL)
}

/// The index of the newest turn's first item: the last `user` message (0 when there is none).
fn newest_turn(request: &Map<String, Value>) -> usize {
    request
        .get("input")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .rposition(|item| item.get("role").and_then(Value::as_str) == Some("user"))
        })
        .unwrap_or(0)
}

/// The parts that name a file, in the order a call takes them: the newest turn's, in the order written, then earlier items
/// newest first.
fn priority<'a>(named: &[&'a Slot], newest: usize) -> Vec<&'a Slot> {
    let mut current: Vec<&Slot> = named.iter().copied().filter(|s| s.item >= newest).collect();
    let mut earlier: Vec<&Slot> = named.iter().copied().filter(|s| s.item < newest).collect();
    current.sort_by_key(|s| (s.item, s.part));
    earlier.sort_by_key(|s| (std::cmp::Reverse(s.item), s.part));
    current.extend(earlier);
    current
}

/// Every `input_file` and `input_image` part of the input's messages, checked for what needs no read: a part that names a file
/// has a well-formed id, no part mixes an id with its bytes, no `file_url` is taken, and `refuse` refuses an `input_file`.
fn scan(request: &Map<String, Value>, mode: FilesMode) -> Result<Vec<Slot>, FileRefusal> {
    let mut slots = Vec::new();
    let Some(Value::Array(items)) = request.get("input") else {
        return Ok(slots);
    };
    for (item, value) in items.iter().enumerate() {
        let Some(Value::Array(content)) = value.get("content") else {
            continue;
        };
        for (part, value) in content.iter().enumerate() {
            let is_image = match value.get("type").and_then(Value::as_str) {
                Some("input_file") => false,
                Some("input_image") => true,
                _ => continue,
            };
            if !is_image {
                if present(value, "file_url") {
                    return Err(FileRefusal::Unsupported(Unsupported::FileUrl));
                }
                if mode == FilesMode::Refuse {
                    return Err(FileRefusal::Unsupported(Unsupported::Refused));
                }
            }
            let own = if is_image { "image_url" } else { "file_data" };
            let id = if present(value, "file_id") {
                if present(value, own) {
                    return Err(FileRefusal::Unsupported(Unsupported::IdAndData));
                }
                // An id that is not an id is not looked up: it would go into a store's key.
                let raw = value
                    .get("file_id")
                    .and_then(Value::as_str)
                    .ok_or(FileRefusal::NotFound)?;
                let parsed = FileId::parse(raw).ok_or(FileRefusal::NotFound)?;
                Some((raw.to_owned(), parsed))
            } else {
                None
            };
            slots.push(Slot {
                item,
                part,
                is_image,
                id,
            });
        }
    }
    Ok(slots)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(item: usize, part: usize) -> Slot {
        Slot {
            item,
            part,
            is_image: false,
            id: None,
        }
    }

    #[tokio::test]
    async fn the_standard_reader_sends_a_pdf_to_the_pdf_reader_and_text_to_utf8() {
        let pdf = crate::testkit::FakeDocumentText::saying("from the pdf reader");
        let reader = StandardReader::new(pdf);
        let limits = DocumentLimits::default();
        let got = reader
            .text(DocumentKind::Pdf, Bytes::from_static(b"%PDF-"), &limits)
            .await
            .unwrap();
        assert_eq!(got.text, "from the pdf reader");
        let got = reader
            .text(DocumentKind::Csv, Bytes::from_static(b"a,b"), &limits)
            .await
            .unwrap();
        assert_eq!(got.text, "a,b");
        assert_eq!(
            reader
                .text(DocumentKind::Json, Bytes::from_static(&[0xff]), &limits)
                .await,
            Err(DocumentError::Unreadable)
        );
    }

    #[test]
    fn the_newest_turn_comes_first_then_earlier_ones_newest_first() {
        let slots = [
            slot(0, 0),
            slot(2, 1),
            slot(2, 0),
            slot(4, 0),
            slot(6, 0),
            slot(6, 1),
        ];
        let named: Vec<&Slot> = slots.iter().collect();
        // The last user message is item 4: items 4 and 6 are the newest turn.
        let order: Vec<(usize, usize)> = priority(&named, 4)
            .iter()
            .map(|s| (s.item, s.part))
            .collect();
        assert_eq!(order, [(4, 0), (6, 0), (6, 1), (2, 0), (2, 1), (0, 0)]);
    }

    #[test]
    fn the_newest_turn_is_the_last_user_message() {
        let request = json!({"input": [
            {"role": "user", "content": []},
            {"role": "assistant", "content": []},
            {"role": "user", "content": []},
            {"type": "function_call_output"},
        ]});
        assert_eq!(newest_turn(request.as_object().unwrap()), 2);
        assert_eq!(newest_turn(&Map::new()), 0);
    }
}
