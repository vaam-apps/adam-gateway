//! Fakes for the ports, for this crate's tests and for the next slices'. Nothing here is used in a
//! release build's request path.

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::Mutex;

use crate::budget::{BudgetDecision, BudgetSource, BudgetUnavailable};
use crate::document::{DocumentError, DocumentKind, DocumentLimits, DocumentText, DocumentTextOut};
use crate::file_source::{FileSource, FileSourceError, StoredFile};
use crate::identity::Caller;
use crate::usage::{UsageError, UsageEvent, UsageSink};

/// A usage sink that keeps what it is given.
#[derive(Debug, Default)]
pub struct MemoryUsageSink {
    events: Mutex<Vec<UsageEvent>>,
}

impl MemoryUsageSink {
    /// What has been recorded so far.
    pub async fn events(&self) -> Vec<UsageEvent> {
        self.events.lock().await.clone()
    }

    /// Wait (up to two seconds) until `count` events are in, then return them. The gateway records
    /// from a task after the answer, so a test must wait for it.
    pub async fn wait_for(&self, count: usize) -> Vec<UsageEvent> {
        for _ in 0..200 {
            let events = self.events().await;
            if events.len() >= count {
                return events;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        self.events().await
    }
}

#[async_trait]
impl UsageSink for MemoryUsageSink {
    async fn record(&self, event: UsageEvent) -> Result<(), UsageError> {
        self.events.lock().await.push(event);
        Ok(())
    }
}

/// A usage sink that always fails: a test of what the gateway does when the sink is down.
#[derive(Clone, Copy, Debug, Default)]
pub struct FailingUsageSink;

#[async_trait]
impl UsageSink for FailingUsageSink {
    async fn record(&self, _event: UsageEvent) -> Result<(), UsageError> {
        Err(UsageError::Unavailable)
    }
}

/// A budget source with one fixed answer.
#[derive(Clone, Copy, Debug)]
pub struct FixedBudget(pub Result<BudgetDecision, BudgetUnavailable>);

#[async_trait]
impl BudgetSource for FixedBudget {
    async fn check(&self, _caller: &Caller) -> Result<BudgetDecision, BudgetUnavailable> {
        self.0
    }
}

/// What [`FakeTreasury`] answers to `getAllowed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AllowedScript {
    /// `allowed: true`.
    Allowed,
    /// `allowed: false`, refused by this check (`balance`, `debt_limit`, `member_cap`).
    Refused(&'static str),
    /// This HTTP status, with adam-treasury's error shape.
    Status(u16),
    /// adam-treasury's refusal of an owner with no account to choose a currency from: a 422 `unknown_account`.
    NoAccount,
    /// This body, as it is, with a 200: an answer that does not read as a verdict.
    Raw(&'static str),
    /// A verdict of `allowed: true`, after this many milliseconds.
    SlowAllowed(u64),
}

/// One `getAllowed` request the fake saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowedRequest {
    /// The `Authorization` header.
    pub authorization: Option<String>,
    /// The `x-account-id` header: the owner, to a headers-mode adam-treasury.
    pub account_id: Option<String>,
    /// The `x-edge-sub` header: the person acting, to a headers-mode adam-treasury.
    pub edge_sub: Option<String>,
    /// The JSON body.
    pub body: serde_json::Value,
}

/// A stand-in of adam-treasury's HTTP surface for the balance check: `POST /v1/$procs/getAllowed` answered as scripted, in the
/// shape of adam-treasury's `AllowedRow` (its SDK's schema; amounts are decimal strings). It applies no rule
/// and checks no header. Any other path is a 404.
pub struct FakeTreasury {
    /// Its root URL, for `adam_billing::Settings::new`.
    pub url: String,
    script: std::sync::Arc<Mutex<AllowedScript>>,
    seen: std::sync::Arc<Mutex<Vec<AllowedRequest>>>,
}

impl FakeTreasury {
    /// Serve on a loopback port, answering `script`.
    ///
    /// # Panics
    /// When no loopback port can be bound (a test machine fault).
    pub async fn start(script: AllowedScript) -> Self {
        use axum::extract::State;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse as _;

        type Shared = (
            std::sync::Arc<Mutex<AllowedScript>>,
            std::sync::Arc<Mutex<Vec<AllowedRequest>>>,
        );

        async fn get_allowed(
            State((script, seen)): State<Shared>,
            headers: HeaderMap,
            body: bytes::Bytes,
        ) -> axum::response::Response {
            let header = |name: &str| {
                headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            seen.lock().await.push(AllowedRequest {
                authorization: header("authorization"),
                account_id: header("x-account-id"),
                edge_sub: header("x-edge-sub"),
                body: serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
            });
            let row = |allowed: bool, refused: Option<&str>| {
                serde_json::json!({
                    "allowed": allowed, "refused": refused,
                    "balanceMicros": "0", "availableMicros": "0", "debtMicros": "0", "debtLimitMicros": null,
                    "pastLimit": false, "memberSpentMicros": "0", "memberCapMicros": null,
                    "memberRemainingMicros": null, "currency": "EXA", "accountId": null
                })
            };
            let script = script.lock().await.clone();
            match script {
                AllowedScript::Allowed => axum::Json(row(true, None)).into_response(),
                AllowedScript::Refused(check) => {
                    axum::Json(row(false, Some(check))).into_response()
                }
                AllowedScript::Status(status) => (
                    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    axum::Json(serde_json::json!({"message": "unavailable: the stand-in says so"})),
                )
                    .into_response(),
                AllowedScript::NoAccount => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    axum::Json(
                        serde_json::json!({"code": "VALIDATION", "message": "unknown_account: the owner has no account"}),
                    ),
                )
                    .into_response(),
                AllowedScript::Raw(text) => (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    text,
                )
                    .into_response(),
                AllowedScript::SlowAllowed(ms) => {
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    axum::Json(row(true, None)).into_response()
                }
            }
        }

        let script = std::sync::Arc::new(Mutex::new(script));
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route("/v1/$procs/getAllowed", axum::routing::post(get_allowed))
            .with_state((script.clone(), seen.clone()));
        #[allow(clippy::expect_used)]
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        #[allow(clippy::expect_used)]
        let url = format!(
            "http://{}",
            listener.local_addr().expect("the bound address")
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { url, script, seen }
    }

    /// What it answers from now on.
    pub async fn answer(&self, script: AllowedScript) {
        *self.script.lock().await = script;
    }

    /// Every `getAllowed` request so far.
    pub async fn seen(&self) -> Vec<AllowedRequest> {
        self.seen.lock().await.clone()
    }
}

/// A response store that never answers: a test of what the gateway does when the store is down (a write is a warning and a
/// metric, never a failed call; a read is a 503).
#[derive(Clone, Copy, Debug, Default)]
pub struct FailingResponseStore;

#[async_trait]
impl crate::store::ResponseStore for FailingResponseStore {
    async fn put(
        &self,
        _account: &str,
        _id: &str,
        _record: &crate::store::StoredResponse,
        _input_items: &[serde_json::Value],
    ) -> Result<(), crate::store::StoreError> {
        Err(crate::store::StoreError)
    }

    async fn get(
        &self,
        _account: &str,
        _id: &str,
    ) -> Result<Option<crate::store::StoredResponse>, crate::store::StoreError> {
        Err(crate::store::StoreError)
    }

    async fn input_items(
        &self,
        _account: &str,
        _id: &str,
    ) -> Result<Option<Vec<serde_json::Value>>, crate::store::StoreError> {
        Err(crate::store::StoreError)
    }

    async fn delete(&self, _account: &str, _id: &str) -> Result<bool, crate::store::StoreError> {
        Err(crate::store::StoreError)
    }

    async fn append_event(
        &self,
        _account: &str,
        _id: &str,
        _data: &str,
    ) -> Result<(), crate::store::StoreError> {
        Err(crate::store::StoreError)
    }

    async fn events(
        &self,
        _account: &str,
        _id: &str,
        _from: usize,
        _limit: usize,
    ) -> Result<Vec<String>, crate::store::StoreError> {
        Err(crate::store::StoreError)
    }

    async fn set_marker(
        &self,
        _account: &str,
        _id: &str,
        _marker: crate::store::Marker,
        _value: u64,
    ) -> Result<(), crate::store::StoreError> {
        Err(crate::store::StoreError)
    }

    async fn marker(
        &self,
        _account: &str,
        _id: &str,
        _marker: crate::store::Marker,
    ) -> Result<Option<u64>, crate::store::StoreError> {
        Err(crate::store::StoreError)
    }

    async fn purge_account(&self, _account: &str) -> Result<u64, crate::store::StoreError> {
        Err(crate::store::StoreError)
    }
}

/// Slots in flight, by account and slot id, each with its lease's end.
type Leases = std::collections::HashMap<String, std::collections::HashMap<String, i64>>;

/// An in-memory store of the in-flight cap's slots ([`crate::in_flight::InFlightStore`]), as the Redis adapter keeps them:
/// a take drops the leases that ended at or before its `now`. It can be taken down, and a test can plant a slot that a
/// replica which died left behind.
#[derive(Debug, Default)]
pub struct MemoryInFlight {
    leases: Mutex<Leases>,
    down: std::sync::atomic::AtomicBool,
    takes: std::sync::atomic::AtomicU64,
    renewals: std::sync::atomic::AtomicU64,
}

impl MemoryInFlight {
    /// An empty store.
    #[must_use]
    pub fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self::default())
    }

    /// Make every call fail (`true`) or answer again (`false`).
    pub fn set_down(&self, down: bool) {
        self.down.store(down, std::sync::atomic::Ordering::SeqCst);
    }

    /// Put a slot whose lease ends at `until`, as a replica that died leaves it.
    pub async fn plant(&self, account: &str, slot: &str, until: i64) {
        self.leases
            .lock()
            .await
            .entry(account.to_owned())
            .or_default()
            .insert(slot.to_owned(), until);
    }

    /// The slots of `account` whose lease has not ended at `now`.
    pub async fn held(&self, account: &str, now: i64) -> usize {
        self.leases.lock().await.get(account).map_or(0, |slots| {
            slots.values().filter(|until| **until > now).count()
        })
    }

    /// Wait (up to two seconds) until `account` holds `count` slots at `now`, and return what it holds then. A slot is
    /// given back from a task after the call, so a test must wait for it.
    pub async fn wait_held(&self, account: &str, now: i64, count: usize) -> usize {
        for _ in 0..200 {
            if self.held(account, now).await == count {
                return count;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        self.held(account, now).await
    }

    /// How many takes were asked, refused ones included.
    #[must_use]
    pub fn takes(&self) -> u64 {
        self.takes.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many renewals were asked.
    #[must_use]
    pub fn renewals(&self) -> u64 {
        self.renewals.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn check(&self) -> Result<(), adam_request_verify::error::StoreError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            Err(adam_request_verify::error::StoreError)
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl crate::in_flight::InFlightStore for MemoryInFlight {
    async fn take(
        &self,
        account: &str,
        slot: &str,
        lease: adam_request_verify::ports::Lease,
        max: u64,
    ) -> Result<bool, adam_request_verify::error::StoreError> {
        self.takes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.check()?;
        let mut leases = self.leases.lock().await;
        let slots = leases.entry(account.to_owned()).or_default();
        slots.retain(|_, until| *until > lease.now);
        if u64::try_from(slots.len()).unwrap_or(u64::MAX) >= max {
            return Ok(false);
        }
        slots.insert(slot.to_owned(), lease.until);
        Ok(true)
    }

    async fn renew(
        &self,
        account: &str,
        slot: &str,
        lease: adam_request_verify::ports::Lease,
    ) -> Result<(), adam_request_verify::error::StoreError> {
        self.renewals
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.check()?;
        let mut leases = self.leases.lock().await;
        if let Some(slots) = leases.get_mut(account) {
            slots.retain(|_, until| *until > lease.now);
            if let Some(until) = slots.get_mut(slot) {
                *until = lease.until;
            }
        }
        Ok(())
    }

    async fn release(
        &self,
        account: &str,
        slot: &str,
    ) -> Result<(), adam_request_verify::error::StoreError> {
        self.check()?;
        if let Some(slots) = self.leases.lock().await.get_mut(account) {
            slots.remove(slot);
        }
        Ok(())
    }
}

/// One call a [`FakeDocumentText`] saw. The bytes are kept as they came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentCall {
    /// The kind asked for.
    pub kind: DocumentKind,
    /// The bytes given.
    pub bytes: Bytes,
    /// The limits given.
    pub limits: DocumentLimits,
}

/// A [`DocumentText`] with scripted answers that records its calls. It answers from the front of the script, then
/// repeats the last answer; with an empty script every call is [`DocumentError::Unavailable`].
#[derive(Debug, Default)]
pub struct FakeDocumentText {
    script: Mutex<Vec<Result<DocumentTextOut, DocumentError>>>,
    calls: Mutex<Vec<DocumentCall>>,
}

impl FakeDocumentText {
    /// A fake that answers with `answers`, in order.
    pub fn new(answers: Vec<Result<DocumentTextOut, DocumentError>>) -> Self {
        FakeDocumentText {
            script: Mutex::new(answers),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// A fake that always answers with this text.
    pub fn saying(text: &str) -> Self {
        Self::new(vec![Ok(DocumentTextOut::new(text.to_owned()))])
    }

    /// A fake that always fails with this error.
    pub fn failing(error: DocumentError) -> Self {
        Self::new(vec![Err(error)])
    }

    /// The calls seen so far.
    pub async fn calls(&self) -> Vec<DocumentCall> {
        self.calls.lock().await.clone()
    }
}

#[async_trait]
impl DocumentText for FakeDocumentText {
    async fn text(
        &self,
        kind: DocumentKind,
        bytes: Bytes,
        limits: &DocumentLimits,
    ) -> Result<DocumentTextOut, DocumentError> {
        self.calls.lock().await.push(DocumentCall {
            kind,
            bytes,
            limits: *limits,
        });
        let mut script = self.script.lock().await;
        match script.len() {
            0 => Err(DocumentError::Unavailable),
            1 => script[0].clone(),
            _ => script.remove(0),
        }
    }
}

/// The conformance suite of the [`DocumentText`] port. Every adapter runs it (ADR-AG-0009, decision 3):
///
/// ```ignore
/// document_text_conformance!(
///     my_adapter_conforms,
///     adapter = MyAdapter::new(),     // an expression, evaluated once per test
///     kind = DocumentKind::PlainText, // a kind the adapter reads
///     sample = Bytes::from_static(b"hello"),   // a good file of that kind
///     expect = "hello",               // the text it gives
///     blank = Bytes::from_static(b" \n"),      // a good file with no text: the answer says `empty`
///     hostile = Bytes::from_static(b"\xff\x00"), // bytes that are not a good file: an error or text, never a panic
///     timeout_probe = None,           // `Some(bytes)`: a file that cannot finish in a millisecond
/// );
/// ```
///
/// It checks that a good file gives its text, that the text cap holds (one byte under the text is `TooLarge`, the text's
/// own length passes), that a blank file is flagged `empty`, that a time limit holds, and that no panic escapes.
#[macro_export]
macro_rules! document_text_conformance {
    (
        $name:ident,
        adapter = $adapter:expr,
        kind = $kind:expr,
        sample = $sample:expr,
        expect = $expect:expr,
        blank = $blank:expr,
        hostile = $hostile:expr,
        timeout_probe = $probe:expr $(,)?
    ) => {
        mod $name {
            #![allow(unused_imports)]
            use super::*;
            use $crate::document::{DocumentError, DocumentLimits, DocumentText};

            fn limits() -> DocumentLimits {
                DocumentLimits {
                    max_text_bytes: 1 << 20,
                    timeout: ::std::time::Duration::from_secs(60),
                }
            }

            #[tokio::test]
            async fn a_good_file_gives_its_text() {
                let out = ($adapter).text($kind, $sample, &limits()).await.unwrap();
                assert_eq!(out.text, $expect);
                assert!(!out.empty);
            }

            #[tokio::test]
            async fn the_text_cap_holds() {
                let adapter = $adapter;
                let len = ($expect).len();
                let at = DocumentLimits {
                    max_text_bytes: len,
                    ..limits()
                };
                assert_eq!(
                    adapter.text($kind, $sample, &at).await.unwrap().text,
                    $expect
                );
                let under = DocumentLimits {
                    max_text_bytes: len - 1,
                    ..limits()
                };
                assert_eq!(
                    adapter.text($kind, $sample, &under).await,
                    Err(DocumentError::TooLarge)
                );
            }

            #[tokio::test]
            async fn a_file_with_no_text_is_flagged_empty() {
                let out = ($adapter).text($kind, $blank, &limits()).await.unwrap();
                assert!(out.empty);
                assert!(out.text.trim().is_empty());
            }

            #[tokio::test]
            async fn the_time_limit_holds() {
                let probe: Option<::bytes::Bytes> = $probe;
                let Some(probe) = probe else { return };
                let tight = DocumentLimits {
                    timeout: ::std::time::Duration::from_millis(1),
                    ..limits()
                };
                assert_eq!(
                    ($adapter).text($kind, probe, &tight).await,
                    Err(DocumentError::TimedOut)
                );
            }

            #[tokio::test]
            async fn no_panic_escapes() {
                let adapter = ::std::sync::Arc::new($adapter);
                let task =
                    ::tokio::spawn(async move { adapter.text($kind, $hostile, &limits()).await });
                // The task finished: a panic in it would be a `JoinError`.
                let joined = task.await;
                assert!(joined.is_ok(), "the adapter panicked");
            }
        }
    };
}

/// A caller of this account, with no other fact.
pub fn caller(account_id: &str) -> Caller {
    Caller {
        account_id: account_id.to_owned(),
        person_id: None,
        azp: None,
        thread_id: None,
        message_id: None,
        project: None,
    }
}

/// A [`FileSource`] over a few files in memory, each owned by one account, that records what it was asked.
#[derive(Debug, Default)]
pub struct FakeFileSource {
    files: Mutex<Vec<(String, String, StoredFile)>>,
    asked: Mutex<Vec<(String, String)>>,
}

impl FakeFileSource {
    /// A store holding these files, each as (account, file id, file).
    pub fn new(files: Vec<(&str, &str, StoredFile)>) -> Self {
        FakeFileSource {
            files: Mutex::new(
                files
                    .into_iter()
                    .map(|(account, id, file)| (account.to_owned(), id.to_owned(), file))
                    .collect(),
            ),
            asked: Mutex::new(Vec::new()),
        }
    }

    /// The (account, id) pairs asked for so far.
    pub async fn asked(&self) -> Vec<(String, String)> {
        self.asked.lock().await.clone()
    }
}

#[async_trait]
impl FileSource for FakeFileSource {
    async fn fetch(
        &self,
        caller: &Caller,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<StoredFile, FileSourceError> {
        self.asked
            .lock()
            .await
            .push((caller.account_id.clone(), file_id.to_owned()));
        let files = self.files.lock().await;
        let found = files
            .iter()
            .find(|(account, id, _)| *account == caller.account_id && id == file_id)
            .map(|(_, _, file)| file.clone())
            .ok_or(FileSourceError::NotFound)?;
        if found.bytes.len() > max_bytes {
            return Err(FileSourceError::TooLarge);
        }
        Ok(found)
    }
}

/// The conformance suite of the [`FileSource`] port. Every adapter runs it (ADR-AG-0009, amended):
///
/// ```ignore
/// file_source_conformance!(
///     my_source_conforms,
///     source = make_source_with(("acct-a", "file-1", b"hello")), // an async-free expression, once per test
///     owner = "acct-a", id = "file-1", other = "acct-b", missing = "file-9", bytes = b"hello",
/// );
/// ```
///
/// The source must hold `id` for `owner` and nothing for `other`. It checks that the owner reads the bytes, that another
/// account and an unknown id are both `NotFound` (the same answer), and that a file over `max_bytes` is `TooLarge`.
#[macro_export]
macro_rules! file_source_conformance {
    (
        $name:ident,
        source = $source:expr,
        owner = $owner:expr,
        id = $id:expr,
        other = $other:expr,
        missing = $missing:expr,
        bytes = $bytes:expr $(,)?
    ) => {
        mod $name {
            #![allow(unused_imports)]
            use super::*;
            use $crate::file_source::{FileSource, FileSourceError};
            use $crate::testkit::caller;

            #[tokio::test]
            async fn the_owner_reads_the_file() {
                let got = ($source)
                    .fetch(&caller($owner), $id, 1 << 20)
                    .await
                    .unwrap();
                assert_eq!(&got.bytes[..], $bytes);
            }

            #[tokio::test]
            async fn another_account_gets_not_found_never_the_bytes() {
                assert_eq!(
                    ($source).fetch(&caller($other), $id, 1 << 20).await,
                    Err(FileSourceError::NotFound)
                );
            }

            #[tokio::test]
            async fn an_unknown_id_is_the_same_not_found() {
                assert_eq!(
                    ($source).fetch(&caller($owner), $missing, 1 << 20).await,
                    Err(FileSourceError::NotFound)
                );
            }

            #[tokio::test]
            async fn a_file_over_max_bytes_is_too_large() {
                let len = ($bytes).len();
                assert!(($source).fetch(&caller($owner), $id, len).await.is_ok());
                assert_eq!(
                    ($source).fetch(&caller($owner), $id, len - 1).await,
                    Err(FileSourceError::TooLarge)
                );
            }
        }
    };
}

/// A [`crate::project::access::ProjectAccess`] in memory: who may count which chat for which project. It can be taken down.
#[derive(Debug, Default)]
pub struct FakeProjectAccess {
    grants: Mutex<
        Vec<(
            crate::project::access::AccessQuestion,
            crate::project::access::Access,
        )>,
    >,
    asked: Mutex<Vec<crate::project::access::AccessQuestion>>,
    down: std::sync::atomic::AtomicBool,
}

impl FakeProjectAccess {
    /// Nobody is of any project.
    #[must_use]
    pub fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self::default())
    }

    /// Answer `question` with `access` from now on, or with "none" (`None`).
    pub async fn answer(
        &self,
        question: crate::project::access::AccessQuestion,
        access: Option<crate::project::access::Access>,
    ) {
        let mut grants = self.grants.lock().await;
        grants.retain(|(asked, _)| *asked != question);
        grants.extend(access.map(|access| (question, access)));
    }

    /// Make every call fail (`true`) or answer again (`false`).
    pub fn set_down(&self, down: bool) {
        self.down.store(down, std::sync::atomic::Ordering::SeqCst);
    }

    /// How often it was asked.
    pub async fn asked(&self) -> usize {
        self.asked.lock().await.len()
    }
}

#[async_trait]
impl crate::project::access::ProjectAccess for FakeProjectAccess {
    async fn access(
        &self,
        question: &crate::project::access::AccessQuestion,
    ) -> Result<Option<crate::project::access::Access>, crate::project::access::AccessUnavailable>
    {
        self.asked.lock().await.push(question.clone());
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(crate::project::access::AccessUnavailable);
        }
        Ok(self
            .grants
            .lock()
            .await
            .iter()
            .find(|(asked, _)| asked == question)
            .map(|(_, access)| access.clone()))
    }
}

/// The conformance suite of the [`crate::project::access::ProjectAccess`] port. Every adapter runs it:
///
/// ```ignore
/// project_access_conformance!(
///     my_access_conforms,
///     access = make_access_that_grants(question(), granted()).await, // an async expression, once per test
///     question = question(), granted = granted(),
/// );
/// ```
///
/// The adapter must grant exactly `question`. It checks that the grant comes back whole, and that another project, chat or
/// person has no access, which is an answer and never an error.
#[macro_export]
macro_rules! project_access_conformance {
    (
        $name:ident,
        access = $access:expr,
        question = $question:expr,
        granted = $granted:expr $(,)?
    ) => {
        mod $name {
            #![allow(unused_imports)]
            use super::*;
            use $crate::project::access::ProjectAccess as _;

            #[tokio::test]
            async fn a_member_in_a_chat_of_the_project_has_access() {
                let access = $access;
                assert_eq!(access.access(&$question).await, Ok(Some($granted)));
            }

            #[tokio::test]
            async fn another_project_chat_or_person_has_none() {
                let access = $access;
                let mut project = $question;
                project.project = "00000000-0000-4000-8000-00000000ffff".to_owned();
                let mut thread = $question;
                thread.thread.push('x');
                let mut subject = $question;
                subject.subject.push('x');
                for question in [project, thread, subject] {
                    assert_eq!(access.access(&question).await, Ok(None), "{question:?}");
                }
            }
        }
    };
}
