/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(missing_docs)]

//! A memory cache implementing the logic specified in <http://tools.ietf.org/html/rfc7234>
//! and <http://tools.ietf.org/html/rfc7232>.

use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use headers::{
    CacheControl, ContentRange, Expires, HeaderMapExt, LastModified, Pragma, Range, Vary,
};
use http::{HeaderMap, Method, StatusCode, header};
use log::{debug, error};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::http_status::HttpStatus;
use net_traits::request::Request;
use net_traits::response::{Response, ResponseBody};
use net_traits::{CacheEntryDescriptor, FetchMetadata, Metadata, ResourceFetchTiming};
use parking_lot::Mutex as ParkingLotMutex;
use quick_cache::sync::{Cache, DefaultLifecycle, PlaceholderGuard};
use quick_cache::{DefaultHashBuilder, UnitWeighter};
use servo_arc::Arc;
use servo_config::pref;
use servo_url::ServoUrl;
use tokio::sync::mpsc::{UnboundedSender as TokioSender, unbounded_channel as unbounded};
use tokio::sync::{OwnedRwLockWriteGuard, RwLock as TokioRwLock};

use crate::fetch::methods::{Data, DoneChannel};

/// The key used to differentiate requests in the cache.
#[derive(Clone, Eq, Hash, MallocSizeOf, PartialEq)]
pub struct CacheKey {
    url: ServoUrl,
}

impl CacheKey {
    /// Create a cache-key from a request.
    pub fn new(request: &Request) -> CacheKey {
        CacheKey {
            url: request.current_url(),
        }
    }

    /// Create a cache-key from a resolved URL.
    pub fn from_url(url: ServoUrl) -> CacheKey {
        CacheKey { url }
    }
}

/// A complete cached resource.
#[derive(Clone, MallocSizeOf)]
pub struct CachedResource {
    #[conditional_malloc_size_of]
    request_headers: Arc<ParkingLotMutex<HeaderMap>>,
    #[conditional_malloc_size_of]
    body: Arc<ParkingLotMutex<ResponseBody>>,
    #[conditional_malloc_size_of]
    aborted: Arc<AtomicBool>,
    #[conditional_malloc_size_of]
    awaiting_body: Arc<ParkingLotMutex<Vec<TokioSender<Data>>>>,
    metadata: CachedMetadata,
    location_url: Option<Result<ServoUrl, String>>,
    status: HttpStatus,
    url_list: Vec<ServoUrl>,
    expires: Duration,
    last_validated: Instant,
}

/// Metadata about a loaded resource, such as is obtained from HTTP headers.
#[derive(Clone, MallocSizeOf)]
struct CachedMetadata {
    /// Headers
    #[conditional_malloc_size_of]
    pub headers: Arc<ParkingLotMutex<HeaderMap>>,
    /// Final URL after redirects.
    pub final_url: ServoUrl,
    /// MIME type / subtype.
    pub content_type: Option<String>,
    /// Character set.
    pub charset: Option<String>,
    /// HTTP Status
    pub status: HttpStatus,
}
/// Wrapper around a cached response, including information on re-validation needs
pub(crate) struct CachedResponse {
    /// The response constructed from the cached resource
    pub response: Response,
    /// The entry whose validators will be sent, if stale.
    pub revalidation: Option<Revalidation>,
}

// Each insertion owns a distinct request header map. Range slices share it
// with their source. Keep that identity, not a vector index, across the fetch.
pub(crate) struct Revalidation(Arc<ParkingLotMutex<HeaderMap>>);

impl Revalidation {
    pub(crate) fn find(self, resources: &mut [CachedResource]) -> Option<&mut CachedResource> {
        resources.iter_mut().find(|resource| {
            Arc::ptr_eq(&self.0, &resource.request_headers) &&
                !resource.aborted.load(Ordering::Acquire)
        })
    }
}

type CacheEntry = std::sync::Arc<TokioRwLock<Vec<CachedResource>>>;
type QuickCache = Cache<CacheKey, CacheEntry, UnitWeighter>;
type OurLifecycle = DefaultLifecycle<CacheKey, CacheEntry>;
type QuickCachePlaceeholderGuard<'a> =
    PlaceholderGuard<'a, CacheKey, CacheEntry, UnitWeighter, DefaultHashBuilder, OurLifecycle>;

/// A simple memory cache.
/// Elements will be evicted based on the cache heuristic. We weight elements
/// by the number of entries per given url. We evict currently a whole url.
/// The cache makes extensive use of `Arc::unwrap_or_clone or` and `Arc::into_inner`
/// to modify the cached entries. This is ok because `CachedResource` are cheap to clone
pub struct HttpCache {
    /// cached responses.
    entries: QuickCache,
}

impl MallocSizeOf for HttpCache {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        self.entries
            .iter()
            .map(|(_key, entry)| entry.blocking_read().size_of(ops))
            .sum()
    }
}

impl Default for HttpCache {
    fn default() -> Self {
        let size = pref!(network_http_cache_size)
            .try_into()
            .expect("http_cache_size needs to fit into u64");
        Self {
            entries: Cache::new(size),
        }
    }
}

/// Determine if a response is cacheable by default <https://tools.ietf.org/html/rfc7231#section-6.1>
fn is_cacheable_by_default(status_code: StatusCode) -> bool {
    matches!(
        status_code.as_u16(),
        200 | 203 | 204 | 206 | 300 | 301 | 404 | 405 | 410 | 414 | 501
    )
}

/// Determine if a given response is cacheable.
/// Based on <https://tools.ietf.org/html/rfc7234#section-3>
fn response_is_cacheable(metadata: &Metadata) -> bool {
    // TODO: if we determine that this cache should be considered shared:
    // 1. check for absence of private response directive <https://tools.ietf.org/html/rfc7234#section-5.2.2.6>
    // 2. check for absence of the Authorization header field.
    let mut is_cacheable = false;
    let headers = metadata.headers.as_ref().unwrap();
    // construct_response cannot select a response with a wildcard Vary member.
    if headers.typed_get::<Vary>().is_some_and(|vary| vary.is_any()) {
        return false;
    }
    if headers.contains_key(header::EXPIRES) ||
        headers.contains_key(header::LAST_MODIFIED) ||
        headers.contains_key(header::ETAG)
    {
        is_cacheable = true;
    }
    if let Some(ref directive) = headers.typed_get::<CacheControl>() {
        if directive.no_store() {
            return false;
        }
        if directive.public() ||
            directive.s_max_age().is_some() ||
            directive.max_age().is_some() ||
            directive.no_cache()
        {
            // If cache-control is understood, we can use it and ignore pragma.
            return true;
        }
    }
    if let Some(pragma) = headers.typed_get::<Pragma>() &&
        pragma.is_no_cache()
    {
        return false;
    }
    is_cacheable
}

/// Calculating Age
/// <https://tools.ietf.org/html/rfc7234#section-4.2.3>
fn calculate_response_age(response: &Response) -> Duration {
    // TODO: follow the spec more closely (Date headers, request/response lag, ...)
    response
        .headers
        .get(header::AGE)
        .and_then(|age_header| age_header.to_str().ok())
        .and_then(|age_string| age_string.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_default()
}

/// Determine the expiry date from relevant headers,
/// or uses a heuristic if none are present.
fn get_response_expiry(response: &Response) -> Duration {
    // Calculating Freshness Lifetime <https://tools.ietf.org/html/rfc7234#section-4.2.1>
    let age = calculate_response_age(response);
    let now = SystemTime::now();
    if let Some(directives) = response.headers.typed_get::<CacheControl>() {
        if directives.no_cache() {
            // Requires validation on first use.
            return Duration::ZERO;
        }
        if let Some(max_age) = directives.max_age().or(directives.s_max_age()) {
            return max_age.saturating_sub(age);
        }
    }
    match response.headers.typed_get::<Expires>() {
        Some(expiry) => {
            // `duration_since` fails if `now` is later than `expiry_time` in which case,
            // this whole thing return `Duration::ZERO`.
            let expiry_time: SystemTime = expiry.into();
            return expiry_time.duration_since(now).unwrap_or(Duration::ZERO);
        },
        // Malformed Expires header, shouldn't be used to construct a valid response.
        None if response.headers.contains_key(header::EXPIRES) => return Duration::ZERO,
        _ => {},
    }
    // Calculating Heuristic Freshness
    // <https://tools.ietf.org/html/rfc7234#section-4.2.2>
    if let Some(ref code) = response.status.try_code() {
        // <https://tools.ietf.org/html/rfc7234#section-5.5.4>
        // Since presently we do not generate a Warning header field with a 113 warn-code,
        // 24 hours minus response age is the max for heuristic calculation.
        let max_heuristic = Duration::from_secs(24 * 60 * 60).saturating_sub(age);
        let heuristic_freshness = if let Some(last_modified) =
            // If the response has a Last-Modified header field,
            // caches are encouraged to use a heuristic expiration value
            // that is no more than some fraction of the interval since that time.
            response.headers.typed_get::<LastModified>()
        {
            // `time_since_last_modified` will be `Duration::ZERO` if `last_modified` is
            // after `now`.
            let last_modified: SystemTime = last_modified.into();
            let time_since_last_modified = now.duration_since(last_modified).unwrap_or_default();

            // A typical setting of this fraction might be 10%.
            let raw_heuristic_calc = time_since_last_modified / 10;
            if raw_heuristic_calc < max_heuristic {
                raw_heuristic_calc
            } else {
                max_heuristic
            }
        } else {
            max_heuristic
        };
        if is_cacheable_by_default(*code) {
            // Status codes that are cacheable by default can use heuristics to determine freshness.
            return heuristic_freshness;
        }
        // Other status codes can only use heuristic freshness if the public cache directive is present.
        if let Some(ref directives) = response.headers.typed_get::<CacheControl>() &&
            directives.public()
        {
            return heuristic_freshness;
        }
    }
    // Requires validation upon first use as default.
    Duration::ZERO
}

/// Request Cache-Control Directives
/// <https://tools.ietf.org/html/rfc7234#section-5.2.1>
fn get_expiry_adjustment_from_request_headers(request: &Request, expires: Duration) -> Duration {
    let Some(directive) = request.headers.typed_get::<CacheControl>() else {
        return expires;
    };

    if let Some(max_age) = directive.max_stale() {
        return expires + max_age;
    }

    match directive.max_age() {
        Some(max_age) if expires > max_age => return Duration::ZERO,
        Some(max_age) => return expires - max_age,
        None => {},
    };

    if let Some(min_fresh) = directive.min_fresh() {
        if expires < min_fresh {
            return Duration::ZERO;
        }
        return expires - min_fresh;
    }

    if directive.no_cache() || directive.no_store() {
        return Duration::ZERO;
    }

    expires
}

/// Make a response from one representation. A range owns only the requested
/// bytes; the stored headers and body still describe the original response.
fn create_cached_response(
    request: &Request,
    resource: &CachedResource,
    headers: &HeaderMap,
    done_chan: &mut DoneChannel,
) -> Option<Response> {
    if resource.aborted.load(Ordering::Acquire) {
        return None;
    }
    debug!("creating a cached response for {:?}", request.url());
    let timing = ResourceFetchTiming::new(request.timing_type());
    let mut response = Response::new(resource.metadata.final_url.clone(), timing);
    *done_chan = None;
    if let Some(value) = request.headers.get(header::RANGE) {
        // Multipart responses require a boundary and headers for every part.
        if value.as_bytes().contains(&b',')
            || request
                .headers
                .get_all(header::RANGE)
                .iter()
                .nth(1)
                .is_some()
        {
            return None;
        }
        let range = request.headers.typed_get::<Range>()?;
        let body = resource.body.lock();
        let ResponseBody::Done(bytes) = &*body else {
            return None;
        };
        let (origin, total) = match resource.status.try_code()? {
            StatusCode::OK => (0, bytes.len() as u64),
            StatusCode::PARTIAL_CONTENT => {
                let stored = headers.typed_get::<ContentRange>()?;
                let (first, last) = stored.bytes_range()?;
                let total = stored.bytes_len()?;
                if last >= total || last - first + 1 != bytes.len() as u64 {
                    return None;
                }
                (first, total)
            },
            _ => return None,
        };
        let (Bound::Included(start), end) = range.satisfiable_ranges(total).next()? else {
            return None;
        };
        // Content-Range uses inclusive positions in the full representation.
        let last = total.checked_sub(1)?;
        let end = match end {
            Bound::Included(end) => end.min(last),
            Bound::Unbounded => last,
            Bound::Excluded(_) => return None,
        };
        if start > end {
            return None;
        }
        let first_index = usize::try_from(start.checked_sub(origin)?).ok()?;
        let last_index = usize::try_from(end.checked_sub(origin)?).ok()?;
        let slice = bytes.get(first_index..=last_index)?;
        *response.body.lock() = ResponseBody::Done(slice.to_vec());
        response.status = StatusCode::PARTIAL_CONTENT.into();
        response.headers = headers.clone();
        response
            .headers
            .typed_insert(ContentRange::bytes(start..=end, total).ok()?);
        response
            .headers
            .typed_insert(headers::ContentLength(slice.len() as u64));
    } else {
        if resource.status.try_code()? == StatusCode::PARTIAL_CONTENT {
            return None;
        }
        response.status.clone_from(&resource.status);
        response.headers = headers.clone();
        response.body = resource.body.clone();
        response.aborted = resource.aborted.clone();
        // Register under the same lock order as update_awaiting_consumers.
        let mut awaiting = resource.awaiting_body.lock();
        if let ResponseBody::Receiving(_) = *resource.body.lock() {
            debug!("existing body is in progress");
            let (sender, receiver) = unbounded();
            *done_chan = Some((sender.clone(), receiver));
            awaiting.push(sender);
        }
    }
    response.location_url.clone_from(&resource.location_url);
    response.url_list.clone_from(&resource.url_list);
    response.referrer = request.referrer.to_url().cloned();
    response.referrer_policy = request.referrer_policy;
    Some(response)
}

/// Constructing Responses from Caches.
/// <https://www.rfc-editor.org/rfc/rfc9111#section-4>
pub(crate) fn construct_response(
    request: &Request,
    done_chan: &mut DoneChannel,
    cache_result: &[CachedResource],
) -> Option<CachedResponse> {
    if pref!(network_http_cache_disabled) || request.method != Method::GET {
        return None;
    }

    for resource in cache_result.iter().rev() {
        if resource.aborted.load(Ordering::Acquire) {
            continue;
        }
        let headers = resource.metadata.headers.lock();
        if let Some(vary) = headers.typed_get::<Vary>() {
            // RFC 9111 §4.1: absence only matches absence. Compare all field lines.
            let original = resource.request_headers.lock();
            if vary.is_any()
                || vary
                    .iter_strs()
                    .any(|name| original.get_all(name) != request.headers.get_all(name))
            {
                continue;
            }
        }

        // A newer partial may supersede an older full response. If the newest
        // match cannot cover the request, fetch it instead of mixing versions.
        let response = create_cached_response(request, resource, &headers, done_chan)?;
        let expires = get_expiry_adjustment_from_request_headers(request, resource.expires);
        let stale = resource.last_validated.elapsed() >= expires;
        return Some(CachedResponse {
            response,
            revalidation: stale.then(|| Revalidation(resource.request_headers.clone())),
        });
    }
    None
}

/// Freshening Stored Responses upon Validation.
/// <https://www.rfc-editor.org/rfc/rfc9111#section-4.3.4>
pub fn refresh(
    request: &Request,
    mut response: Response,
    done_chan: &mut DoneChannel,
    cached_resource: &mut CachedResource,
) -> Option<Response> {
    assert_eq!(response.status, StatusCode::NOT_MODIFIED);
    let mut headers = cached_resource.metadata.headers.lock();
    // A 304 validates the representation, not the dimensions of stored bytes.
    response.headers.remove(header::CONTENT_LENGTH);
    response.headers.remove(header::CONTENT_RANGE);
    headers.extend(response.headers);
    let refreshed = create_cached_response(request, cached_resource, &headers, done_chan)?;
    cached_resource.expires = get_response_expiry(&refreshed);
    cached_resource.last_validated = Instant::now();
    Some(refreshed)
}

pub(crate) fn invalidate_cached_resources(cached_resources: &mut [CachedResource]) {
    for cached_resource in cached_resources.iter_mut() {
        cached_resource.expires = Duration::ZERO;
    }
}

fn resolve_location_url(
    request: &Request,
    response: &Response,
    header_name: header::HeaderName,
) -> Option<ServoUrl> {
    response
        .headers
        .get(header_name)
        .and_then(|value| value.to_str().ok())
        .and_then(|location| request.current_url().join(location).ok())
}

// The loader inserts at headers, before a transfer can fail. Only a completed
// full response at the end of this bucket may supersede earlier full bodies.
fn retire_superseded(resources: &mut Vec<CachedResource>, response: &Response) {
    let Some(latest) = resources.last() else {
        return;
    };
    if latest.status != StatusCode::OK ||
        !Arc::ptr_eq(&latest.body, &response.body) ||
        latest.aborted.load(Ordering::Acquire) ||
        !latest.body.try_lock().is_some_and(|body| body.is_done())
    {
        return;
    }

    let headers = latest.metadata.headers.clone();
    let headers = headers.lock();
    let vary = headers.typed_get::<Vary>();
    if headers.contains_key(header::VARY) &&
        vary.as_ref().is_none_or(|v| {
            v.is_any() || v.iter_strs().next().is_none() ||
                v.iter_strs()
                    .any(|name| http::HeaderName::from_bytes(name.as_bytes()).is_err())
        })
    {
        return;
    }
    let selected = latest.request_headers.clone();
    let selected = selected.lock();
    resources.retain(|old| {
        // A pending revalidation pins request_headers. Completed readers hold
        // their own body Arc, so dropping the cache reference preserves them.
        if Arc::ptr_eq(&old.body, &response.body) ||
            !old.request_headers.is_unique() ||
            old.status != StatusCode::OK ||
            old.aborted.load(Ordering::Acquire) ||
            !old.awaiting_body.lock().is_empty() ||
            !old.body.try_lock().is_some_and(|body| body.is_done())
        {
            return true;
        }
        let old_headers = old.metadata.headers.lock();
        if old_headers.get_all(header::VARY) != headers.get_all(header::VARY) {
            return true;
        }
        vary.as_ref().is_some_and(|v| {
            let original = old.request_headers.lock();
            v.iter_strs()
                .any(|name| original.get_all(name) != selected.get_all(name))
        })
    });
}

impl HttpCache {
    /// Wake-up consumers of cached resources
    /// whose response body was still receiving data when the resource was constructed,
    /// and whose response has now either been completed or cancelled.
    pub(crate) async fn update_awaiting_consumers(&self, request: &Request, response: &Response) {
        let entry_key = CacheKey::new(request);

        let cached_resources = match self.entries.get(&entry_key) {
            None => return,
            Some(resources) => resources,
        };

        let actual_response = response.actual_response();

        // Ensure we only wake-up consumers of relevant resources,
        // ie we don't want to wake-up 200 awaiting consumers with a 206.
        let lock = cached_resources.read().await;
        let relevant_cached_resources = lock.iter().filter(|resource| {
            if actual_response.is_network_error() {
                return *resource.body.lock() == ResponseBody::Empty;
            }
            resource.status == actual_response.status
        });

        for cached_resource in relevant_cached_resources {
            let mut awaiting_consumers = cached_resource.awaiting_body.lock();
            if awaiting_consumers.is_empty() {
                continue;
            }
            let to_send = if cached_resource.aborted.load(Ordering::Acquire) {
                // In the case of an aborted fetch,
                // wake-up all awaiting consumers.
                // Each will then start a new network request.
                // TODO: Wake-up only one consumer, and make it the producer on which others wait.
                Data::Cancelled
            } else {
                match *cached_resource.body.lock() {
                    ResponseBody::Done(_) | ResponseBody::Empty => Data::Done,
                    ResponseBody::Receiving(_) => {
                        continue;
                    },
                }
            };
            for done_sender in awaiting_consumers.drain(..) {
                let _ = done_sender.send(to_send.clone());
            }
        }

        if lock.len() > 1 &&
            matches!(actual_response.cache_state, net_traits::response::CacheState::None)
        {
            drop(lock);
            if let Ok(mut resources) = cached_resources.try_write() {
                retire_superseded(&mut resources, actual_response);
            }
        }
    }

    /// Returns descriptors for cache entries currently stored in this cache.
    pub(crate) fn cache_entry_descriptors(&self) -> Vec<CacheEntryDescriptor> {
        self.entries
            .iter()
            .map(|(key, _)| CacheEntryDescriptor::new(key.url.to_string()))
            .collect()
    }

    /// Clear the contents of this cache.
    pub(crate) fn clear(&self) {
        self.entries.clear();
    }

    /// Insert a response for `request` into the cache (used by tests that need direct access).
    pub async fn store(&self, request: &Request, response: &Response) {
        let guard = self.get_or_guard(CacheKey::new(request)).await;
        guard.insert(request, response);
    }

    /// Try to construct a cached response for `request`.
    pub async fn construct_response(
        &self,
        request: &Request,
        done_chan: &mut DoneChannel,
    ) -> Option<Response> {
        let entry = self.entries.get(&CacheKey::new(request))?;
        let cached_resources = entry.read().await;
        construct_response(request, done_chan, cached_resources.as_slice())
            .map(|cached| cached.response)
    }

    /// Invalidate cache entries referenced by Location/Content-Location headers.
    pub(crate) async fn invalidate_related_urls(
        &self,
        request: &Request,
        response: &Response,
        skip_key: &CacheKey,
    ) {
        for header_name in &[header::LOCATION, header::CONTENT_LOCATION] {
            if let Some(location_url) = resolve_location_url(request, response, header_name.clone())
            {
                let location_key = CacheKey::from_url(location_url);
                if &location_key != skip_key {
                    self.invalidate_entry(&location_key).await;
                }
            }
        }
    }

    async fn invalidate_entry(&self, key: &CacheKey) {
        if let Some(entry) = self.entries.get(key) {
            let mut guarded_resources = entry.write().await;
            invalidate_cached_resources(guarded_resources.as_mut_slice());
        }
    }

    /// If the value exist in the cache, return it. If the value does not exist, return a guard you can use to insert values in the cache.
    /// If the guard is alive, all other accesses to this function will block.
    pub async fn get_or_guard(&self, entry_key: CacheKey) -> CachedResourcesOrGuard<'_> {
        match self.entries.get_value_or_guard_async(&entry_key).await {
            Ok(val) => CachedResourcesOrGuard::Value(val.write_owned().await),
            Err(guard) => CachedResourcesOrGuard::Guard(guard),
        }
    }
}

/// Returns an writeable entry into the cache or a guard for insertint an entry
/// The guard will block other queries to the cache entry in both cases.
pub enum CachedResourcesOrGuard<'a> {
    /// The value of the resource in the cache.
    Value(OwnedRwLockWriteGuard<Vec<CachedResource>>),
    /// A guard that blocks requests to the cache entry this guard is for.
    Guard(QuickCachePlaceeholderGuard<'a>),
}

impl<'a> CachedResourcesOrGuard<'a> {
    /// Insert into the cache according to http spec
    pub fn insert(self, request: &Request, response: &Response) {
        if pref!(network_http_cache_disabled) {
            return;
        }

        if request.method != Method::GET {
            // Only Get requests are cached.
            return;
        }
        if request.headers.contains_key(header::AUTHORIZATION) {
            // https://tools.ietf.org/html/rfc7234#section-3.1
            // A shared cache MUST NOT use a cached response
            // to a request with an Authorization header field
            //
            // TODO: unless a cache directive that allows such
            // responses to be stored is present in the response.
            return;
        };
        let metadata = match response.metadata() {
            Ok(FetchMetadata::Filtered {
                filtered: _,
                unsafe_: metadata,
            }) |
            Ok(FetchMetadata::Unfiltered(metadata)) => metadata,
            _ => return,
        };
        if !response_is_cacheable(&metadata) {
            return;
        }
        let expiry = get_response_expiry(response);
        let cacheable_metadata = CachedMetadata {
            headers: Arc::new(ParkingLotMutex::new(response.headers.clone())),
            final_url: metadata.final_url,
            content_type: metadata.content_type.map(|v| v.0.to_string()),
            charset: metadata.charset,
            status: metadata.status,
        };
        let entry_resource = CachedResource {
            request_headers: Arc::new(ParkingLotMutex::new(request.headers.clone())),
            body: response.body.clone(),
            aborted: response.aborted.clone(),
            awaiting_body: Arc::new(ParkingLotMutex::new(vec![])),
            metadata: cacheable_metadata,
            location_url: response.location_url.clone(),
            status: response.status.clone(),
            url_list: response.url_list.clone(),
            expires: expiry,
            last_validated: Instant::now(),
        };

        match self {
            CachedResourcesOrGuard::Value(mut owned_rw_lock_write_guard) => {
                owned_rw_lock_write_guard.push(entry_resource);
            },
            CachedResourcesOrGuard::Guard(placeholder_guard) => {
                if placeholder_guard
                    .insert(std::sync::Arc::new(TokioRwLock::new(vec![entry_resource])))
                    .is_err()
                {
                    error!("Could not insert into cache");
                }
            },
        }
    }

    /// If the guard is a value, return it as a mut reference. If the guard is a guard, return None
    pub fn try_as_mut(&mut self) -> Option<&mut Vec<CachedResource>> {
        match self {
            CachedResourcesOrGuard::Value(owned_rw_lock_write_guard) => {
                Some(owned_rw_lock_write_guard.as_mut())
            },
            CachedResourcesOrGuard::Guard(_) => None,
        }
    }
}
