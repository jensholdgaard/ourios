//! An object store that can be made unreachable: while down, every call
//! fails as a lost connection would.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use futures::StreamExt as _;
use object_store::path::Path as Key;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use ourios_parquet::Store;

type BoxStream<T> = futures::stream::BoxStream<'static, T>;

const UP: u8 = 0;
const DOWN: u8 = 1;
const DENIED: u8 = 2;

/// Switches the store returned with it.
pub(crate) struct Outage(Arc<AtomicU8>);

impl Outage {
    pub(crate) fn begin(&self) {
        self.0.store(DOWN, Ordering::SeqCst);
    }

    /// Every call fails as one the store refuses the credentials for.
    pub(crate) fn deny(&self) {
        self.0.store(DENIED, Ordering::SeqCst);
    }

    pub(crate) fn end(&self) {
        self.0.store(UP, Ordering::SeqCst);
    }
}

/// `store`, behind a switch that takes it down.
pub(crate) fn over(store: Store) -> (Store, Outage) {
    let down = Arc::new(AtomicU8::new(UP));
    let switch = Arc::clone(&down);
    let wrapped = store.wrap_backend(move |inner| {
        Arc::new(OutageStore {
            inner,
            down: switch,
        })
    });
    (wrapped, Outage(down))
}

#[derive(Debug)]
struct OutageStore {
    inner: Arc<dyn ObjectStore>,
    down: Arc<AtomicU8>,
}

fn unreachable() -> object_store::Error {
    object_store::Error::Generic {
        store: "outage",
        source: "the object store is unreachable".into(),
    }
}

impl OutageStore {
    fn reachable(&self) -> object_store::Result<()> {
        match self.down.load(Ordering::SeqCst) {
            UP => Ok(()),
            DENIED => Err(object_store::Error::PermissionDenied {
                path: String::new(),
                source: "the store refused the credentials".into(),
            }),
            _ => Err(unreachable()),
        }
    }

    fn failing<T: Send + 'static>(&self) -> Option<BoxStream<object_store::Result<T>>> {
        self.reachable()
            .err()
            .map(|e| futures::stream::once(async move { Err(e) }).boxed())
    }
}

impl std::fmt::Display for OutageStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OutageStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for OutageStore {
    async fn put_opts(
        &self,
        location: &Key,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.reachable()?;
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Key,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.reachable()?;
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Key,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.reachable()?;
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<object_store::Result<Key>>,
    ) -> BoxStream<object_store::Result<Key>> {
        self.failing()
            .unwrap_or_else(|| self.inner.delete_stream(locations))
    }

    fn list(&self, prefix: Option<&Key>) -> BoxStream<object_store::Result<ObjectMeta>> {
        self.failing().unwrap_or_else(|| self.inner.list(prefix))
    }

    async fn list_with_delimiter(&self, prefix: Option<&Key>) -> object_store::Result<ListResult> {
        self.reachable()?;
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Key,
        to: &Key,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.reachable()?;
        self.inner.copy_opts(from, to, options).await
    }
}
