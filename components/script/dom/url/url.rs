/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::default::Default;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use net_traits::blob_url_store::parse_blob_url;
use script_bindings::cell::DomRefCell;
use script_bindings::cformat;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto_and_cx};
use servo_url::{ImmutableOrigin, ServoUrl};
use url::Url;
use uuid::Uuid;

use crate::dom::bindings::codegen::Bindings::URLBinding::URLMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::blob::Blob;
use crate::dom::globalscope::GlobalScope;
use crate::dom::url::urlhelper::UrlHelper;
use crate::dom::url::urlsearchparams::URLSearchParams;

/// <https://url.spec.whatwg.org/#url>
#[dom_struct]
#[expect(clippy::upper_case_acronyms)]
pub(crate) struct URL {
    reflector_: Reflector,

    /// <https://url.spec.whatwg.org/#concept-url-url>
    #[no_trace]
    url: DomRefCell<ServoUrl>,

    /// <https://url.spec.whatwg.org/#dom-url-searchparams>
    search_params: MutNullableDom<URLSearchParams>,
}

impl URL {
    fn new_inherited(url: ServoUrl) -> URL {
        URL {
            reflector_: Reflector::new(),
            url: DomRefCell::new(url),
            search_params: Default::default(),
        }
    }

    fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        url: ServoUrl,
    ) -> DomRoot<URL> {
        reflect_dom_object_with_proto_and_cx(Box::new(URL::new_inherited(url)), global, proto, cx)
    }

    pub(crate) fn query_pairs(&self) -> Vec<(String, String)> {
        self.url
            .borrow()
            .as_url()
            .query_pairs()
            .into_owned()
            .collect()
    }

    pub(crate) fn origin(&self) -> ImmutableOrigin {
        self.url.borrow().origin()
    }

    fn sync_query(&self) {
        if let Some(params) = self.search_params.get() && params.query_dirty() {
            params.write_query(self.url.borrow_mut().as_mut_url());
        }
    }

    /// <https://w3c.github.io/FileAPI/#unicodeBlobURL>
    fn unicode_serialization_blob_url(origin: &ImmutableOrigin, id: &Uuid) -> String {
        // Step 1. Let result be the empty string.
        // Step 2. Append the string "blob:" to result.
        let mut result = "blob:".to_string();

        // Step 3. Let settings be the current settings object.
        // Step 4. Let origin be settings’s origin.
        // Step 5. Let serialized be the ASCII serialization of origin.
        // Step 6. If serialized is "null", set it to an implementation-defined value.
        // Step 7. Append serialized to result.
        // N.B. We leave it as "null" right now.
        result.push_str(&origin.ascii_serialization());

        // Step 8. Append U+0024 SOLIDUS (/) to result.
        result.push('/');

        // Step 9. Generate a UUID [RFC4122] as a string and append it to result.
        result.push_str(&id.to_string());

        // Step 10. Return result.
        result
    }
}

impl URLMethods<crate::DomTypeHolder> for URL {
    /// <https://url.spec.whatwg.org/#constructors>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        url: USVString,
        base: Option<USVString>,
    ) -> Fallible<DomRoot<URL>> {
        // Step 1. Parse url with base.
        let parsed_url = match run_api_url_parser(url, base) {
            Ok(url) => url,
            Err(error) => {
                // Step 2. Throw a TypeError if URL parsing fails.
                return Err(Error::Type(cformat!("could not parse URL: {}", error)));
            },
        };

        // Skip the steps below.
        // Instead of constructing a new `URLSearchParams` object here, construct it
        // on-demand inside `URL::SearchParams`.
        //
        // Step 3. Let query be parsedURL’s query.
        // Step 5. Set this’s query object to a new URLSearchParams object.
        // Step 6. Initialize this’s query object with query.
        // Step 7. Set this’s query object’s URL object to this.

        // Step 4. Set this’s URL to parsedURL.
        Ok(URL::new(cx, global, proto, ServoUrl::from_url(parsed_url)))
    }

    /// <https://url.spec.whatwg.org/#dom-url-canparse>
    fn CanParse(_global: &GlobalScope, url: USVString, base: Option<USVString>) -> bool {
        // Step 1. Let parsedURL be the result of running the API URL parser on url with base, if given.
        let parsed_url = run_api_url_parser(url, base);

        // Step 2. If parsedURL is failure, then return false.
        // Step 3. Return true.
        parsed_url.is_ok()
    }

    /// <https://url.spec.whatwg.org/#dom-url-parse>
    fn Parse(
        cx: &mut JSContext,
        global: &GlobalScope,
        url: USVString,
        base: Option<USVString>,
    ) -> Option<DomRoot<URL>> {
        // Step 1: Let parsedURL be the result of running the API URL parser on url with base,
        // if given.
        // Step 2: If parsedURL is failure, then return null.
        let parsed_url = run_api_url_parser(url, base).ok()?;

        // Step 3: Let url be a new URL object.
        // Step 4: Initialize url with parsedURL.
        // Step 5: Return url.
        // Regarding initialization, the same condition should apply here as stated in the comments
        // in Self::Constructor above - construct it on-demand inside `URL::SearchParams`.
        Some(URL::new(cx, global, None, ServoUrl::from_url(parsed_url)))
    }

    /// <https://w3c.github.io/FileAPI/#dfn-createObjectURL>
    fn CreateObjectURL(global: &GlobalScope, blob: &Blob) -> DOMString {
        // XXX: Second field is an unicode-serialized Origin, it is a temporary workaround
        //      and should not be trusted. See issue https://github.com/servo/servo/issues/11722
        let origin = global.origin();

        let id = global.create_object_url_id(blob);

        DOMString::from(URL::unicode_serialization_blob_url(origin.immutable(), &id))
    }

    /// <https://w3c.github.io/FileAPI/#dfn-revokeObjectURL>
    fn RevokeObjectURL(global: &GlobalScope, url: DOMString) {
        // If the value provided for the url argument is not a Blob URL OR
        // if the value provided for the url argument does not have an entry in the Blob URL Store,
        // this method call does nothing. User agents may display a message on the error console.
        if let Ok(url) = ServoUrl::parse(&url.str()) &&
            url.fragment().is_none() &&
            let Ok((id, _)) = parse_blob_url(&url)
        {
            global.revoke_object_url(id);
        }
    }

    /// <https://url.spec.whatwg.org/#dom-url-hash>
    fn Hash(&self) -> USVString {
        UrlHelper::Hash(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-hash>
    fn SetHash(&self, value: USVString) {
        // Removing a fragment can strip trailing spaces from a queryless opaque path.
        self.sync_query();
        UrlHelper::SetHash(&mut self.url.borrow_mut(), value);
    }

    /// <https://url.spec.whatwg.org/#dom-url-host>
    fn Host(&self) -> USVString {
        UrlHelper::Host(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-host>
    fn SetHost(&self, value: USVString) {
        UrlHelper::SetHost(&mut self.url.borrow_mut(), value);
    }

    /// <https://url.spec.whatwg.org/#dom-url-hostname>
    fn Hostname(&self) -> USVString {
        UrlHelper::Hostname(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-hostname>
    fn SetHostname(&self, value: USVString) {
        UrlHelper::SetHostname(&mut self.url.borrow_mut(), value);
    }

    /// <https://url.spec.whatwg.org/#dom-url-href>
    fn Href(&self) -> USVString {
        self.sync_query();
        UrlHelper::Href(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-href>
    fn SetHref(&self, value: USVString) -> ErrorResult {
        match run_api_url_parser(value, None) {
            Ok(url) => {
                if let Some(params) = self.search_params.get() &&
                    (params.query_dirty() || self.url.borrow().query() != url.query())
                {
                    params.set_list(url.query_pairs().into_owned().collect());
                }
                *self.url.borrow_mut() = ServoUrl::from_url(url);
                Ok(())
            },
            Err(error) => Err(Error::Type(cformat!("could not parse URL: {}", error))),
        }
    }

    /// <https://url.spec.whatwg.org/#dom-url-password>
    fn Password(&self) -> USVString {
        UrlHelper::Password(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-password>
    fn SetPassword(&self, value: USVString) {
        UrlHelper::SetPassword(&mut self.url.borrow_mut(), value);
    }

    /// <https://url.spec.whatwg.org/#dom-url-pathname>
    fn Pathname(&self) -> USVString {
        self.sync_query();
        UrlHelper::Pathname(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-pathname>
    fn SetPathname(&self, value: USVString) {
        UrlHelper::SetPathname(&mut self.url.borrow_mut(), value);
    }

    /// <https://url.spec.whatwg.org/#dom-url-port>
    fn Port(&self) -> USVString {
        UrlHelper::Port(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-port>
    fn SetPort(&self, value: USVString) {
        UrlHelper::SetPort(&mut self.url.borrow_mut(), value);
    }

    /// <https://url.spec.whatwg.org/#dom-url-protocol>
    fn Protocol(&self) -> USVString {
        UrlHelper::Protocol(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-protocol>
    fn SetProtocol(&self, value: USVString) {
        UrlHelper::SetProtocol(&mut self.url.borrow_mut(), value);
    }

    /// <https://url.spec.whatwg.org/#dom-url-origin>
    fn Origin(&self) -> USVString {
        UrlHelper::Origin(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-search>
    fn Search(&self) -> USVString {
        self.sync_query();
        UrlHelper::Search(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-search>
    fn SetSearch(&self, value: USVString) {
        UrlHelper::SetSearch(&mut self.url.borrow_mut(), value);
        if let Some(search_params) = self.search_params.get() {
            search_params.set_list(self.query_pairs());
        }
    }

    /// <https://url.spec.whatwg.org/#dom-url-searchparams>
    fn SearchParams(&self, cx: &mut JSContext) -> DomRoot<URLSearchParams> {
        self.search_params
            .or_init(|| URLSearchParams::new(cx, &self.global(), Some(self)))
    }

    /// <https://url.spec.whatwg.org/#dom-url-username>
    fn Username(&self) -> USVString {
        UrlHelper::Username(&self.url.borrow())
    }

    /// <https://url.spec.whatwg.org/#dom-url-username>
    fn SetUsername(&self, value: USVString) {
        UrlHelper::SetUsername(&mut self.url.borrow_mut(), value);
    }

    /// <https://url.spec.whatwg.org/#dom-url-tojson>
    fn ToJSON(&self) -> USVString {
        self.Href()
    }
}

/// <https://url.spec.whatwg.org/#api-url-parser>
fn run_api_url_parser(url: USVString, base: Option<USVString>) -> Result<Url, url::ParseError> {
    // Step 1. Let parsedBase be null.
    // Step 2. If base is non-null:
    // Step 2.1 Set parsedBase to the result of running the basic URL parser on base.
    // Step 2.2 If parsedBase is failure, then return failure.
    let parsed_base = base.map(|base| Url::parse(&base.0)).transpose()?;

    // Step 3. Return the result of running the basic URL parser on url with parsedBase.
    parse_url(&url.0, parsed_base.as_ref(), None)
}

pub(crate) fn parse_url(
    input: &str,
    base: Option<&Url>,
    encoding: url::EncodingOverride<'_>,
) -> Result<Url, url::ParseError> {
    let options = Url::options().base_url(base).encoding_override(encoding);
    // For non-special schemes a backslash is path data. A neutral dot
    // segment keeps the relative parser from treating it as an authority.
    if let Some(base) = base && !base.is_special() && !base.cannot_be_a_base() {
        let path = input.trim_start_matches(|c: char| c <= ' ');
        if path.starts_with('\\') {
            return options.parse(&format!("./{path}"));
        }
        if let Some(rest) = path.strip_prefix('/') &&
            rest.trim_start_matches(['\t', '\n', '\r']).starts_with('\\')
        {
            return options.parse(&format!("/.{path}"));
        }
    }
    let result = options.parse(input);
    // The relative parser consumes only two leading slashes. For special
    // network schemes the authority parser must skip the entire run.
    let mut parsed = if let Err(url::ParseError::EmptyHost) = result &&
        let Some(base) = base && base.is_special() && base.scheme() != "file" &&
        let Some(rest) = input.trim_start_matches(|c: char| c <= ' ').strip_prefix('/')
    {
        Url::options().encoding_override(encoding).parse(&format!("{}:/{rest}", base.scheme()))?
    } else {
        result?
    };
    // In the file and file slash states a drive can replace the path but
    // not the base host. Only two separators enter the file host state.
    if parsed.scheme() == "file" && !parsed.has_host() &&
        let Some(base) = base && base.scheme() == "file" &&
        let Some(host) = base.host_str()
    {
        // Inspect at most the scheme and two separators after preprocessing.
        let prefix: String = input.trim_start_matches(|c: char| c <= ' ')
            .chars()
            .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
            .take(7)
            .map(|c| if c == '\\' { '/' } else { c.to_ascii_lowercase() })
            .collect();
        if !prefix.starts_with("//") && !prefix.starts_with("file://") {
            parsed.set_host(Some(host))?;
        }
    }
    // The URL parser leaves the last opaque-path space before '?' or '#' literal.
    // Encode it before a later search/hash mutation can strip the whole run.
    if parsed.cannot_be_a_base() && (parsed.query().is_some() || parsed.fragment().is_some()) &&
        let Some(prefix) = parsed.path().strip_suffix(' ')
    {
        parsed.set_path(&format!("{prefix}%20"));
    }
    Ok(parsed)
}
