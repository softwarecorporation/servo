/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::LazyLock;

use cssparser::{Parser, ParserInput};
use js::context::JSContext;
use style::color::AbsoluteColor;
use style::stylesheets::{CssRuleType, UrlExtraData};
use style::values::specified::Color;
use style_traits::{ParsingMode, ToCss};
use url::Url;

use crate::css::parser_context_for_anonymous_content;
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::execcommand::basecommand::CommandName;
use crate::dom::selection::Selection;

// HTML's legacy parser treats arbitrary strings (including rgb()) as hex
// digits. Commands instead compare the components of valid CSS colors.
pub(crate) fn parse_command_color(value: &str) -> Option<AbsoluteColor> {
    static URL: LazyLock<UrlExtraData> = LazyLock::new(|| Url::parse("about:blank").unwrap().into());
    let context = parser_context_for_anonymous_content(CssRuleType::Style, ParsingMode::DEFAULT, &URL);
    let mut input = ParserInput::new(value);
    let color = Color::parse_and_compute(&context, &mut Parser::new(&mut input), None).ok()?;
    color.as_absolute().copied()
}

/// <https://w3c.github.io/editing/docs/execCommand/#the-forecolor-command>
/// <https://w3c.github.io/editing/docs/execCommand/#the-backcolor-command>
/// <https://w3c.github.io/editing/docs/execCommand/#the-hilitecolor-command>
pub(crate) fn execute_color_command(
    cx: &mut JSContext,
    document: &Document,
    selection: &Selection,
    command: CommandName,
    value: DOMString,
) -> bool {
    let Some(color) = parse_command_color(&value.str())
        .or_else(|| parse_command_color(&format!("#{value}")))
    else {
        return false;
    };
    selection.set_the_selection_value(cx, Some(color.to_css_string().into()), command, document);
    true
}

pub(crate) fn simple_font_color(value: &str) -> Option<DOMString> {
    let color = parse_command_color(value)?;
    if color.alpha() != Some(cssparser::color::OPAQUE) {
        return None;
    }
    let color = color.into_srgb_legacy();
    let channels = [color.c0()?, color.c1()?, color.c2()?];
    if !channels.iter().all(|v| (0.0..=1.0).contains(v)) {
        return None;
    }
    let [r, g, b] = channels.map(|v| (v * 255.0).round() as u8);
    Some(format!("#{r:02x}{g:02x}{b:02x}").into())
}
