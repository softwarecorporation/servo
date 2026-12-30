/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::{CowRcStr, Parser, ParserInput, SourceLocation};
use selectors::parser::{ParseRelative, SelectorList};
use servo_url::ServoUrl;
use style::selector_parser::{NonTSPseudoClass, PseudoElement, SelectorImpl, SelectorParser};
use style::stylesheets::{Namespaces, Origin, UrlExtraData};
use style_traits::{ParseError, StyleParseErrorKind};

use crate::dom::bindings::error::{Error, Fallible};

// DOM queries match once against the current tree. They don't need the dynamic
// restyle invalidation that gates relational selectors in Servo stylesheets.
struct QueryParser<'a>(SelectorParser<'a>);

impl<'i> selectors::Parser<'i> for QueryParser<'_> {
    type Impl = SelectorImpl;
    type Error = StyleParseErrorKind<'i>;

    fn parse_has(&self) -> bool {
        true
    }

    fn parse_nth_child_of(&self) -> bool {
        true
    }

    fn parse_is_and_where(&self) -> bool {
        self.0.parse_is_and_where()
    }

    fn parse_parent_selector(&self) -> bool {
        self.0.parse_parent_selector()
    }

    fn parse_part(&self) -> bool {
        self.0.parse_part()
    }

    fn parse_host(&self) -> bool {
        self.0.parse_host()
    }

    fn parse_slotted(&self) -> bool {
        self.0.parse_slotted()
    }

    fn parse_non_ts_pseudo_class(
        &self,
        location: SourceLocation,
        name: CowRcStr<'i>,
    ) -> Result<NonTSPseudoClass, ParseError<'i>> {
        self.0.parse_non_ts_pseudo_class(location, name)
    }

    fn parse_non_ts_functional_pseudo_class<'t>(
        &self,
        name: CowRcStr<'i>,
        parser: &mut Parser<'i, 't>,
        after_part: bool,
    ) -> Result<NonTSPseudoClass, ParseError<'i>> {
        self.0
            .parse_non_ts_functional_pseudo_class(name, parser, after_part)
    }

    fn parse_pseudo_element(
        &self,
        location: SourceLocation,
        name: CowRcStr<'i>,
    ) -> Result<PseudoElement, ParseError<'i>> {
        // Stylo lacks a first-line box. Both CSS2 text pseudos have the same
        // query grammar and neither can select a DOM element.
        if name.eq_ignore_ascii_case("first-line") {
            return Ok(PseudoElement::FirstLetter);
        }
        self.0.parse_pseudo_element(location, name)
    }
}

pub(super) fn parse(input: &str, url: ServoUrl) -> Fallible<SelectorList<SelectorImpl>> {
    let parser = QueryParser(SelectorParser {
        stylesheet_origin: Origin::Author,
        namespaces: &Namespaces::default(),
        url_data: &UrlExtraData(url.get_arc()),
        for_supports_rule: false,
    });
    let mut tokens = ParserInput::new(input);
    SelectorList::parse(&parser, &mut Parser::new(&mut tokens), ParseRelative::No)
        .map_err(|_| Error::Syntax(None))
}
