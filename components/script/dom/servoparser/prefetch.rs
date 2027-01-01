/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::ops::Deref;

use html5ever::buffer_queue::BufferQueue;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer as HtmlTokenizer,
};
use html5ever::{Attribute, LocalName, local_name};
use js::jsapi::JSTracer;
use markup5ever::TokenizerResult;
use net_traits::policy_container::PolicyContainer;
use net_traits::request::{
    CorsSettings, CredentialsMode, Destination, Initiator, InsecureRequestsPolicy, ParserMetadata,
    Referrer, RequestClient,
};
use net_traits::{CoreResourceMsg, FetchChannels, ReferrerPolicy, ResourceThreads};
use servo_base::generic_channel::GenericSend;
use servo_base::id::{PipelineId, WebViewId};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::Dom;
use crate::dom::bindings::trace::{CustomTraceable, JSTraceable};
use crate::dom::document::Document;
use crate::dom::html::htmlimageelement::{
    create_source_set, is_supported_image_mime_type, parse_a_srcset_attribute, select_best_source,
};
use crate::dom::html::htmlscriptelement::{HTMLScriptElement, ScriptType, script_fetch_request};
use crate::dom::medialist::MediaList;
use crate::dom::processingoptions::determine_cors_settings_for_token;
use crate::fetch::create_a_potential_cors_request;
use crate::script_module::ScriptFetchOptions;

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Tokenizer {
    #[ignore_malloc_size_of = "Defined in html5ever"]
    inner: TraceableTokenizer,
}

struct TraceableTokenizer(HtmlTokenizer<PrefetchSink>);

impl Deref for TraceableTokenizer {
    type Target = HtmlTokenizer<PrefetchSink>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[expect(unsafe_code)]
unsafe impl JSTraceable for TraceableTokenizer {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        unsafe { CustomTraceable::trace(&self.0, trc) }
    }
}

#[expect(unsafe_code)]
unsafe impl CustomTraceable for PrefetchSink {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        unsafe { <Self as JSTraceable>::trace(self, trc) }
    }
}

impl Tokenizer {
    pub(crate) fn new(document: &Document) -> Self {
        let global = document.global();
        let sink = PrefetchSink {
            origin: document.origin().immutable().clone(),
            pipeline_id: global.pipeline_id(),
            webview_id: document.webview_id(),
            base_url: RefCell::new(None),
            document_url: document.url(),
            referrer: global.get_referrer(),
            referrer_policy: document.get_referrer_policy(),
            resource_threads: document.loader().resource_threads().clone(),
            prefetching: Cell::new(false),
            nonblocking_script_start: Cell::new(false),
            stock_would_enable: Cell::new(false),
            stock_activation: Cell::new(false),
            noscript_depth: Cell::new(0),
            inert_template_depth: Cell::new(0),
            picture_depth: Cell::new(0),
            picture_sources: RefCell::new(None),
            document: Dom::from_ref(document),
            insecure_requests_policy: document.insecure_requests_policy(),
            has_trustworthy_ancestor_origin: document.has_trustworthy_ancestor_or_current_origin(),
            policy_container: global.policy_container(),
            request_client: global.request_client(),
        };
        let options = Default::default();
        let inner = TraceableTokenizer(HtmlTokenizer::new(sink, options));
        Tokenizer { inner }
    }

    pub(crate) fn feed(&self, input: &BufferQueue) {
        while let TokenizerResult::Script(PrefetchHandle) = self.inner.feed(input) {}
    }
}

#[derive(JSTraceable)]
struct PrefetchSink {
    #[no_trace]
    origin: ImmutableOrigin,
    #[no_trace]
    pipeline_id: PipelineId,
    #[no_trace]
    webview_id: WebViewId,
    #[no_trace]
    document_url: ServoUrl,
    #[no_trace]
    base_url: RefCell<Option<ServoUrl>>,
    #[no_trace]
    referrer: Referrer,
    #[no_trace]
    referrer_policy: ReferrerPolicy,
    #[no_trace]
    resource_threads: ResourceThreads,
    prefetching: Cell<bool>,
    nonblocking_script_start: Cell<bool>,
    // Stock activation starts at every script end outside a template. Keep whether it
    // would have started by now, and whether this scanner has gone back to it.
    stock_would_enable: Cell<bool>,
    stock_activation: Cell<bool>,
    noscript_depth: Cell<usize>,
    inert_template_depth: Cell<usize>,
    picture_depth: Cell<usize>,
    #[no_trace]
    picture_sources: RefCell<Option<PendingPicture>>,
    document: Dom<Document>,
    #[no_trace]
    insecure_requests_policy: InsecureRequestsPolicy,
    has_trustworthy_ancestor_origin: bool,
    #[no_trace]
    policy_container: PolicyContainer,
    #[no_trace]
    request_client: RequestClient,
}

#[derive(Default)]
struct PendingPicture {
    sources: Vec<PictureSource>,
    bytes: usize,
}

struct PictureSource {
    media: Option<StrTendril>,
    srcset: StrTendril,
}

/// The prefetch tokenizer produces trivial results
#[derive(Clone, Copy, JSTraceable)]
struct PrefetchHandle;

impl TokenSink for PrefetchSink {
    type Handle = PrefetchHandle;
    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<PrefetchHandle> {
        // A chunk boundary is not a token. Script text, including a start tag
        // hidden by a difference in HTML and SVG parsing, breaks adjacency.
        let nonblocking_start = self.nonblocking_script_start.take();
        let tag = match token {
            Token::TagToken(ref tag) => tag,
            _ => return TokenSinkResult::Continue,
        };
        // The parser can read what follows these tags differently from this scanner, so a
        // script end that the scanner never sees may still block the parser. From here on
        // speculate as the stock scanner does, including each earlier script end.
        // A noscript is raw text for the parser and markup for this scanner.
        if tag.kind == TagKind::StartTag
            && self.inert_template_depth.get() == 0
            && (matches!(
                &tag.name,
                &local_name!("svg")
                    | &local_name!("math")
                    | &local_name!("iframe")
                    | &local_name!("noembed")
                    | &local_name!("noframes")
                    | &local_name!("xmp")
                    | &local_name!("plaintext")
            ) || (self.noscript_depth.get() > 0
                && matches!(
                    &tag.name,
                    &local_name!("script")
                        | &local_name!("style")
                        | &local_name!("title")
                        | &local_name!("textarea")
                )))
        {
            self.stock_activation.set(true);
            if self.stock_would_enable.get() {
                self.prefetching.set(true);
            }
        }
        match (tag.kind, &tag.name) {
            (TagKind::StartTag, &local_name!("noscript")) => {
                self.noscript_depth.set(self.noscript_depth.get() + 1);
                TokenSinkResult::Continue
            },
            (TagKind::EndTag, &local_name!("noscript")) => {
                self.noscript_depth.set(self.noscript_depth.get().saturating_sub(1));
                TokenSinkResult::Continue
            },
            // A template's contents are not siblings of the surrounding picture's img.
            (TagKind::StartTag, &local_name!("template")) => {
                if self.inert_template_depth.get() > 0 ||
                    !self.get_attr(tag, local_name!("shadowrootmode")).is_some_and(|a| {
                        a.value.eq_ignore_ascii_case("open") || a.value.eq_ignore_ascii_case("closed")
                    })
                {
                    self.inert_template_depth.set(self.inert_template_depth.get() + 1);
                }
                TokenSinkResult::Continue
            },
            (TagKind::EndTag, &local_name!("template")) => {
                self.inert_template_depth.set(self.inert_template_depth.get().saturating_sub(1));
                TokenSinkResult::Continue
            },
            (TagKind::StartTag, &local_name!("script")) if self.inert_template_depth.get() > 0 =>
            {
                TokenSinkResult::RawData(RawKind::ScriptData)
            },
            (TagKind::StartTag, &local_name!("style")) => TokenSinkResult::RawData(RawKind::Rawtext),
            (TagKind::StartTag, &local_name!("title") | &local_name!("textarea")) => {
                TokenSinkResult::RawData(RawKind::Rcdata)
            },
            _ if self.inert_template_depth.get() > 0 => TokenSinkResult::Continue,
            // The first blocking script may itself be inside a picture.
            (TagKind::StartTag, &local_name!("picture")) => {
                if self.picture_depth.get() == 0 {
                    self.picture_sources.replace(Some(PendingPicture::default()));
                }
                self.picture_depth.set(self.picture_depth.get() + 1);
                TokenSinkResult::Continue
            },
            (TagKind::EndTag, &local_name!("picture")) => {
                self.picture_depth.set(self.picture_depth.get().saturating_sub(1));
                if self.picture_depth.get() == 0 {
                    self.picture_sources.take();
                }
                TokenSinkResult::Continue
            },
            // The media environment can change between source and img in streamed HTML.
            (TagKind::StartTag, &local_name!("source")) if self.picture_depth.get() == 1 => {
                let mut pending = self.picture_sources.borrow_mut();
                if let Some(picture) = pending.as_mut() &&
                    let Some(set) = self.get_attr(tag, local_name!("srcset")) &&
                    self.get_attr(tag, local_name!("type"))
                        .is_none_or(|a| is_supported_image_mime_type(&a.value))
                {
                    let media = self.get_attr(tag, local_name!("media"));
                    // Bound speculative storage, including pictures with no closing tag.
                    // Leave the entire choice to the DOM if it exceeds the budget.
                    picture.bytes += size_of::<PictureSource>() + set.value.len() +
                        media.map_or(0, |attr| attr.value.len());
                    if picture.bytes > 64 * 1024 {
                        *pending = None;
                    } else {
                        picture.sources.push(PictureSource {
                            media: media.map(|attr| attr.value.clone()),
                            srcset: set.value.clone(),
                        });
                    }
                }
                TokenSinkResult::Continue
            },
            (TagKind::StartTag, &local_name!("script")) => {
                let kind = HTMLScriptElement::script_type_from_attributes(
                    self.get_attr(tag, local_name!("type")).map(|a| &*a.value),
                    self.get_attr(tag, local_name!("language"))
                        .map(|a| &*a.value),
                );
                let src = self.get_attr(tag, local_name!("src"));
                let runnable = matches!(kind, Some(ScriptType::Classic | ScriptType::Module))
                    && (kind != Some(ScriptType::Classic)
                        || self.get_attr(tag, local_name!("nomodule")).is_none())
                    && src.is_none_or(|a| !a.value.is_empty());

                if !self.prefetching.get() {
                    // Don't race the parser through a run of deferred external scripts.
                    // The scanner has no namespace stack: href can load an SVG script,
                    // and ambiguous attributes can hide the end of a raw-text element.
                    self.nonblocking_script_start.set(
                        src.is_some()
                            && (!runnable
                                || kind == Some(ScriptType::Module)
                                || self.get_attr(tag, local_name!("async")).is_some()
                                || self.get_attr(tag, local_name!("defer")).is_some())
                            && !tag.self_closing
                            && !tag.had_duplicate_attributes
                            && self.get_attr(tag, local_name!("href")).is_none()
                            && self.get_attr(tag, local_name!("xlink:href")).is_none()
                            && !tag
                                .attrs
                                .iter()
                                .any(|a| a.name.local.contains('<') || a.value.contains('<')),
                    );
                } else if runnable && let Some(url) = src.and_then(|a| self.resolve_url(&a.value)) {
                    debug!("Prefetch script {}", url);
                    let cors_setting = self.get_cors_settings(tag, local_name!("crossorigin"));
                    let integrity_metadata = self
                        .get_attr(tag, local_name!("integrity"))
                        .map(|attr| String::from(&attr.value))
                        .unwrap_or_default();
                    let cryptographic_nonce = self
                        .get_attr(tag, local_name!("nonce"))
                        .map(|attr| String::from(&attr.value))
                        .unwrap_or_default();
                    let request = script_fetch_request(
                        self.webview_id,
                        url,
                        cors_setting,
                        ScriptFetchOptions {
                            referrer_policy: self.referrer_policy,
                            integrity_metadata,
                            cryptographic_nonce,
                            credentials_mode: CredentialsMode::CredentialsSameOrigin,
                            parser_metadata: ParserMetadata::ParserInserted,
                            render_blocking: false,
                        },
                        self.referrer.clone(),
                    )
                    .insecure_requests_policy(self.insecure_requests_policy)
                    .has_trustworthy_ancestor_origin(self.has_trustworthy_ancestor_origin)
                    .policy_container(self.policy_container.clone())
                    .client(self.request_client.clone())
                    .origin(self.origin.clone())
                    .pipeline_id(Some(self.pipeline_id));
                    let _ = self
                        .resource_threads
                        .send(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch));
                }
                TokenSinkResult::RawData(RawKind::ScriptData)
            },
            (TagKind::StartTag, &local_name!("img")) => {
                // Only speculate for the first img; let the DOM handle malformed pictures.
                let sources = match self.picture_depth.get() {
                    0 => Some(Vec::new()),
                    1 => self.picture_sources.take().map(|picture| picture.sources),
                    _ => None,
                };
                let Some(sources) = sources else {
                    return TokenSinkResult::Continue;
                };
                if !self.prefetching.get() {
                    return TokenSinkResult::Continue;
                }
                if let Some(loading) = self.get_attr(tag, local_name!("loading")) &&
                    loading.value.eq_ignore_ascii_case("lazy")
                {
                    return TokenSinkResult::Continue;
                }
                if let Some(url) = self.image_url(tag, sources) {
                    debug!("Prefetch {} {}", tag.name, url);
                    let mut request = create_a_potential_cors_request(
                        Some(self.webview_id),
                        url,
                        Destination::Image,
                        self.get_cors_settings(tag, local_name!("crossorigin")),
                        None,
                        self.referrer.clone(),
                    )
                    .insecure_requests_policy(self.insecure_requests_policy)
                    .has_trustworthy_ancestor_origin(self.has_trustworthy_ancestor_origin)
                    .policy_container(self.policy_container.clone())
                    .client(self.request_client.clone())
                    .origin(self.origin.clone())
                    .pipeline_id(Some(self.pipeline_id))
                    .referrer_policy(self.get_referrer_policy(tag, local_name!("referrerpolicy")));
                    if self.picture_depth.get() > 0 || self.get_attr(tag, local_name!("srcset")).is_some() {
                        request = request.initiator(Initiator::ImageSet);
                    }

                    let _ = self
                        .resource_threads
                        .send(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch));
                }
                TokenSinkResult::Continue
            },
            (TagKind::StartTag, &local_name!("link")) if self.prefetching.get() => {
                if let Some(rel) = self.get_attr(tag, local_name!("rel")) &&
                    rel.value.eq_ignore_ascii_case("stylesheet") &&
                    let Some(url) = self.get_url(tag, local_name!("href"))
                {
                    debug!("Prefetch {} {}", tag.name, url);
                    let cors_setting = self.get_cors_settings(tag, local_name!("crossorigin"));
                    let referrer_policy =
                        self.get_referrer_policy(tag, local_name!("referrerpolicy"));
                    let integrity_metadata = self
                        .get_attr(tag, local_name!("integrity"))
                        .map(|attr| String::from(&attr.value))
                        .unwrap_or_default();

                    // https://html.spec.whatwg.org/multipage/#default-fetch-and-process-the-linked-resource
                    let request = create_a_potential_cors_request(
                        Some(self.webview_id),
                        url,
                        Destination::Style,
                        cors_setting,
                        None,
                        self.referrer.clone(),
                    )
                    .insecure_requests_policy(self.insecure_requests_policy)
                    .has_trustworthy_ancestor_origin(self.has_trustworthy_ancestor_origin)
                    .policy_container(self.policy_container.clone())
                    .client(self.request_client.clone())
                    .origin(self.origin.clone())
                    .pipeline_id(Some(self.pipeline_id))
                    .referrer_policy(referrer_policy)
                    .integrity_metadata(integrity_metadata);

                    let _ = self
                        .resource_threads
                        .send(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch));
                }
                TokenSinkResult::Continue
            },
            (TagKind::EndTag, &local_name!("script")) => {
                self.stock_would_enable.set(true);
                if self.stock_activation.get()
                    || !nonblocking_start
                    || tag.self_closing
                    || !tag.attrs.is_empty()
                {
                    self.prefetching.set(true);
                }
                TokenSinkResult::Script(PrefetchHandle)
            },
            (TagKind::StartTag, &local_name!("base")) => {
                if let Some(url) = self.get_url(tag, local_name!("href")) &&
                    self.base_url.borrow().is_none()
                {
                    debug!("Setting base {}", url);
                    *self.base_url.borrow_mut() = Some(url);
                }
                TokenSinkResult::Continue
            },
            _ => TokenSinkResult::Continue,
        }
    }
}

impl PrefetchSink {
    fn get_attr<'a>(&'a self, tag: &'a Tag, name: LocalName) -> Option<&'a Attribute> {
        tag.attrs.iter().find(|attr| attr.name.local == name)
    }

    fn image_url(&self, tag: &Tag, picture: Vec<PictureSource>) -> Option<ServoUrl> {
        let selected = picture.into_iter().find_map(|source| {
            if let Some(media) = source.media &&
                !MediaList::matches_environment(&self.document, &media)
            {
                return None;
            }
            let candidates = parse_a_srcset_attribute(&source.srcset);
            (!candidates.is_empty()).then_some(candidates)
        });
        let sources = if let Some(selected) = selected {
            selected
        } else if let Some(srcset) = self.get_attr(tag, local_name!("srcset")) {
            create_source_set(&srcset.value, || {
                self.get_attr(tag, local_name!("src")).map(|attr| attr.value.to_string())
            })
        } else {
            return self.get_url(tag, local_name!("src"));
        };
        let dpr = self.document.window().viewport_details().hidpi_scale_factor.get() as f64;
        if !dpr.is_finite() || dpr <= 0. {
            return None;
        }
        let (winner, _) = select_best_source(sources, dpr, || None)?;
        self.resolve_url(&winner).filter(|url| matches!(url.scheme(), "http" | "https"))
    }

    fn get_url(&self, tag: &Tag, name: LocalName) -> Option<ServoUrl> {
        self.resolve_url(&self.get_attr(tag, name)?.value)
    }

    fn resolve_url(&self, value: &str) -> Option<ServoUrl> {
        let base_url = self.base_url.borrow();
        let base = base_url.as_ref().unwrap_or(&self.document_url);
        ServoUrl::parse_with_base(Some(base), value).ok()
    }

    fn get_referrer_policy(&self, tag: &Tag, name: LocalName) -> ReferrerPolicy {
        self.get_attr(tag, name)
            .map(|attr| ReferrerPolicy::from(&*attr.value))
            .unwrap_or(self.referrer_policy)
    }

    fn get_cors_settings(&self, tag: &Tag, name: LocalName) -> Option<CorsSettings> {
        let attr = self.get_attr(tag, name)?;
        determine_cors_settings_for_token(&attr.value)
    }
}
