//! A request-counting [`ObjectStore`] wrapper for tests that assert how much
//! of the store a query touches (#853): which prefixes it lists, how many keys
//! those listings return, and how many reads it issues.

use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
};

/// One recorded backend request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    /// A recursive `list` under the prefix.
    List(String),
    /// A one-level `list_with_delimiter` under the prefix.
    ListDelimited(String),
    /// A `get_opts` of the key (whole object or a range).
    Get(String),
    /// A `get_opts` asking only for the key's metadata (`HEAD`).
    Head(String),
    /// A `get_ranges` of the key.
    GetRanges(String),
}

#[derive(Default)]
struct Log {
    calls: Vec<Call>,
    /// Keys yielded by recursive `list` streams, in yield order.
    listed_keys: Vec<String>,
}

/// Forwards every request to `inner`, recording the reads and listings.
#[derive(Clone)]
pub(crate) struct CountingStore {
    inner: Arc<dyn ObjectStore>,
    log: Arc<Mutex<Log>>,
}

impl CountingStore {
    pub(crate) fn new(inner: Arc<dyn ObjectStore>) -> Self {
        Self {
            inner,
            log: Arc::default(),
        }
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    pub(crate) fn listed_keys(&self) -> Vec<String> {
        self.lock().listed_keys.clone()
    }

    pub(crate) fn reset(&self) {
        *self.lock() = Log::default();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, call: Call) {
        self.lock().calls.push(call);
    }
}

fn prefix_str(prefix: Option<&Path>) -> String {
    prefix.map(ToString::to_string).unwrap_or_default()
}

impl fmt::Debug for CountingStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CountingStore({})", self.inner)
    }
}

impl fmt::Display for CountingStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CountingStore({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for CountingStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        let key = location.to_string();
        self.record(if options.head {
            Call::Head(key)
        } else {
            Call::Get(key)
        });
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(&self, location: &Path, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        self.record(Call::GetRanges(location.to_string()));
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.record(Call::List(prefix_str(prefix)));
        let log = Arc::clone(&self.log);
        self.inner
            .list(prefix)
            .inspect(move |item| {
                if let Ok(meta) = item {
                    log.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .listed_keys
                        .push(meta.location.to_string());
                }
            })
            .boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.record(Call::ListDelimited(prefix_str(prefix)));
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// Delays (and optionally fails) whole-object GETs per key, recording how
/// many were in flight at once — for tests that need out-of-order
/// completion and failed reads on the remote audit scan.
#[derive(Clone)]
pub(crate) struct SlowStore {
    inner: Arc<dyn ObjectStore>,
    delay: fn(&str) -> Duration,
    fail: Option<String>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
}

impl SlowStore {
    pub(crate) fn new(
        inner: Arc<dyn ObjectStore>,
        delay: fn(&str) -> Duration,
        fail: Option<String>,
    ) -> Self {
        Self {
            inner,
            delay,
            fail,
            in_flight: Arc::default(),
            max_in_flight: Arc::default(),
        }
    }

    pub(crate) fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }
}

impl fmt::Debug for SlowStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SlowStore({})", self.inner)
    }
}

impl fmt::Display for SlowStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SlowStore({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for SlowStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        let key = location.to_string();
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep((self.delay)(&key)).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        if self.fail.as_deref() == Some(key.as_str()) {
            return Err(object_store::Error::Generic {
                store: "SlowStore",
                source: format!("injected GET failure for {key}").into(),
            });
        }
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// A change made to the store by another process, keyed on the object a
/// read is about to fetch.
pub(crate) type GetHook = Box<dyn FnMut(&str) + Send>;

/// Runs a [`GetHook`] before every GET (and HEAD) is forwarded, so a test can
/// change the store between a query's file-set resolution and its scan.
#[derive(Clone)]
pub(crate) struct HookStore {
    inner: Arc<dyn ObjectStore>,
    hook: Arc<Mutex<GetHook>>,
}

impl HookStore {
    pub(crate) fn new(inner: Arc<dyn ObjectStore>, hook: GetHook) -> Self {
        Self {
            inner,
            hook: Arc::new(Mutex::new(hook)),
        }
    }
}

impl fmt::Debug for HookStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HookStore({})", self.inner)
    }
}

impl fmt::Display for HookStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HookStore({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for HookStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        (self.hook.lock().unwrap_or_else(PoisonError::into_inner))(location.as_ref());
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// One-shot hooks run by the local resolver right after it has listed a
/// tenant under a registered root, before it canonicalizes the files it
/// found: the window a commit can delete them in.
type LocalListingHook = (std::path::PathBuf, Box<dyn FnOnce() + Send>);

static LOCAL_LISTING_HOOKS: Mutex<Vec<LocalListingHook>> = Mutex::new(Vec::new());

/// Run `hook` once, the next time the local resolver lists a tenant under
/// `root`.
pub(crate) fn on_local_listing(root: std::path::PathBuf, hook: Box<dyn FnOnce() + Send>) {
    LOCAL_LISTING_HOOKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((root, hook));
}

/// Called by the local resolver: run and drop the first hook registered for
/// a root `tenant_dir` lies under.
pub(crate) fn after_local_listing(tenant_dir: &std::path::Path) {
    let hook = {
        let mut hooks = LOCAL_LISTING_HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        hooks
            .iter()
            .position(|(root, _)| tenant_dir.starts_with(root))
            .map(|index| hooks.remove(index).1)
    };
    if let Some(hook) = hook {
        hook();
    }
}

/// How an [`OutageStore`] answers: up, unreachable, or refusing the
/// credentials.
#[derive(Clone)]
pub(crate) struct Switch(Arc<std::sync::atomic::AtomicU8>);

impl Switch {
    /// Every call fails as an unreachable store's would (RFC 0065 §6.7).
    pub(crate) fn down(&self) {
        self.0.store(1, Ordering::SeqCst);
    }

    /// Every call fails as one the store refuses the credentials for.
    pub(crate) fn deny(&self) {
        self.0.store(2, Ordering::SeqCst);
    }

    /// The next call is refused, and the store is unreachable after it.
    pub(crate) fn refuse_then_down(&self) {
        self.0.store(3, Ordering::SeqCst);
    }
}

/// A store that can go down, or deny every call, behind a [`Switch`].
#[derive(Clone)]
pub(crate) struct OutageStore {
    inner: Arc<dyn ObjectStore>,
    switch: Switch,
}

impl OutageStore {
    /// `inner` behind a switch, and the switch.
    pub(crate) fn new(inner: Arc<dyn ObjectStore>) -> (Self, Switch) {
        let switch = Switch(Arc::new(std::sync::atomic::AtomicU8::new(0)));
        let store = Self {
            inner,
            switch: switch.clone(),
        };
        (store, switch)
    }

    fn up(&self) -> Result<()> {
        let state = self
            .switch
            .0
            .compare_exchange(3, 1, Ordering::SeqCst, Ordering::SeqCst)
            .unwrap_or_else(|state| state);
        match state {
            0 => Ok(()),
            1 => Err(object_store::Error::Generic {
                store: "outage",
                source: Box::new(object_store::client::HttpError::new(
                    object_store::client::HttpErrorKind::Connect,
                    std::io::Error::other("the object store is unreachable"),
                )),
            }),
            _ => Err(object_store::Error::PermissionDenied {
                path: String::new(),
                source: "the store refused the credentials".into(),
            }),
        }
    }
}

impl fmt::Debug for OutageStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OutageStore({})", self.inner)
    }
}

impl fmt::Display for OutageStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OutageStore({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for OutageStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        self.up()?;
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.up()?;
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        self.up()?;
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        match self.up() {
            Ok(()) => self.inner.delete_stream(locations),
            Err(e) => futures::stream::once(async move { Err(e) }).boxed(),
        }
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        match self.up() {
            Ok(()) => self.inner.list(prefix),
            Err(e) => futures::stream::once(async move { Err(e) }).boxed(),
        }
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.up()?;
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.up()?;
        self.inner.copy_opts(from, to, options).await
    }
}
