/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::ToOwned;

use servo_url::ServoUrl;
use url::{Position, Url, quirks};

use crate::dom::bindings::str::USVString;

#[derive(MallocSizeOf)]
pub(crate) struct UrlHelper;

#[expect(non_snake_case)]
impl UrlHelper {
    pub(crate) fn Origin(url: &ServoUrl) -> USVString {
        if url.scheme() == "blob" {
            return USVString(url.origin().ascii_serialization());
        }
        USVString(quirks::origin(url.as_url()))
    }
    pub(crate) fn Href(url: &ServoUrl) -> USVString {
        USVString(quirks::href(url.as_url()).to_owned())
    }
    pub(crate) fn Hash(url: &ServoUrl) -> USVString {
        USVString(quirks::hash(url.as_url()).to_owned())
    }
    pub(crate) fn Host(url: &ServoUrl) -> USVString {
        USVString(quirks::host(url.as_url()).to_owned())
    }
    pub(crate) fn Port(url: &ServoUrl) -> USVString {
        USVString(quirks::port(url.as_url()).to_owned())
    }
    pub(crate) fn Search(url: &ServoUrl) -> USVString {
        USVString(quirks::search(url.as_url()).to_owned())
    }
    pub(crate) fn Hostname(url: &ServoUrl) -> USVString {
        USVString(quirks::hostname(url.as_url()).to_owned())
    }
    pub(crate) fn Password(url: &ServoUrl) -> USVString {
        USVString(quirks::password(url.as_url()).to_owned())
    }
    pub(crate) fn Pathname(url: &ServoUrl) -> USVString {
        USVString(quirks::pathname(url.as_url()).to_owned())
    }
    pub(crate) fn Protocol(url: &ServoUrl) -> USVString {
        USVString(quirks::protocol(url.as_url()).to_owned())
    }
    pub(crate) fn Username(url: &ServoUrl) -> USVString {
        USVString(quirks::username(url.as_url()).to_owned())
    }
    pub(crate) fn SetHash(url: &mut ServoUrl, value: USVString) {
        quirks::set_hash(url.as_mut_url(), &value.0)
    }
    pub(crate) fn SetHost(url: &mut ServoUrl, value: USVString) {
        set_authority(url.as_mut_url(), &value.0, quirks::set_host);
    }
    pub(crate) fn SetPort(url: &mut ServoUrl, value: USVString) {
        // Only an explicitly empty input clears the port. Stripping tabs and
        // newlines from a nonempty input can leave no digits to parse.
        if !value.0.is_empty() && value.0.trim_matches(['\t', '\n', '\r']).is_empty() {
            return;
        }
        let _ = quirks::set_port(url.as_mut_url(), &value.0);
    }
    pub(crate) fn SetSearch(url: &mut ServoUrl, value: USVString) {
        quirks::set_search(url.as_mut_url(), &value.0)
    }
    pub(crate) fn SetPathname(url: &mut ServoUrl, value: USVString) {
        let url = url.as_mut_url();
        if value.0.is_empty() && url.has_authority() && !url.is_special() {
            // An empty host still counts as an authority.
            return url.set_path("");
        }
        let hostless = !url.has_authority() && !url.cannot_be_a_base();
        let guarded = hostless && url.path().starts_with("//");
        quirks::set_pathname(url, &value.0);
        // The serializer's `/.` separates a leading `//` from the scheme.
        // It is outside the path, so set_path cannot add or remove it.
        if hostless && guarded != url.path().starts_with("//") {
            let guard = if guarded { "" } else { "/." };
            let suffix = &url[Position::BeforePath..];
            if let Ok(parsed) = Url::parse(&format!("{}:{guard}{suffix}", url.scheme())) {
                *url = parsed;
            }
        }
    }
    pub(crate) fn SetHostname(url: &mut ServoUrl, value: USVString) {
        set_authority(url.as_mut_url(), &value.0, quirks::set_hostname);
    }
    pub(crate) fn SetPassword(url: &mut ServoUrl, value: USVString) {
        let _ = quirks::set_password(url.as_mut_url(), &value.0);
    }
    pub(crate) fn SetProtocol(url: &mut ServoUrl, value: USVString) {
        let _ = quirks::set_protocol(url.as_mut_url(), &value.0);
    }
    pub(crate) fn SetUsername(url: &mut ServoUrl, value: USVString) {
        let _ = quirks::set_username(url.as_mut_url(), &value.0);
    }
}

fn set_authority(url: &mut Url, value: &str, setter: fn(&mut Url, &str) -> Result<(), ()>) {
    let guarded = !url.has_authority() && url.path().starts_with("//");
    // Once a host exists the previous `/.` is an ordinary dot segment.
    if setter(url, value).is_ok() && guarded && let Ok(parsed) = Url::parse(url.as_str()) {
        *url = parsed;
    }
}
