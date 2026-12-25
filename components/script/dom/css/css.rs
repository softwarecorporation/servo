/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::{Parser, ParserInput, serialize_identifier};
use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::CSSBinding::PropertyDefinition;
use script_bindings::reflector::Reflector;
use style::stylesheets::supports_rule::{Declaration, parse_condition_or_declaration};
use style::stylesheets::{CssRuleType, UrlExtraData};
use style::stylist::RegisterCustomPropertyResult;
use style_traits::ParsingMode;

use super::cssunitvalue::CSSUnitValue;
use crate::css::parser_context_for_anonymous_content;
use crate::dom::bindings::codegen::Bindings::CSSBinding::CSSMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::Window_Binding::WindowMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::window::Window;
use crate::dom::worklet::Worklet;

#[dom_struct]
#[expect(clippy::upper_case_acronyms)]
pub(crate) struct CSS {
    reflector_: Reflector,
}

include!(concat!(env!("OUT_DIR"), "/CSSNumericFactories.rs"));

macro_rules! numeric_factory {
    ($method:ident, $unit:literal) => {
        fn $method(
            cx: &mut JSContext,
            window: &Window,
            value: Finite<f64>,
        ) -> DomRoot<CSSUnitValue> {
            CSSUnitValue::from_valid_unit(cx, window, None, value, $unit.to_owned())
        }
    };
}

impl CSSMethods<crate::DomTypeHolder> for CSS {
    css_numeric_factories!(numeric_factory);

    /// <https://drafts.csswg.org/cssom/#the-css.escape()-method>
    fn Escape(_: &Window, ident: DOMString) -> Fallible<DOMString> {
        if let Some(units) = ident.wide_units() {
            // CSSOM escapes only ASCII. Copy every non-ASCII run, including lone
            // surrogates, without passing it through Rust's Unicode conversion.
            let mut result = Vec::with_capacity(units.len());
            let mut ascii = String::new();
            let mut escaped = String::new();
            for run in units.chunk_by(|a, b| (*a < 128) == (*b < 128)) {
                if run[0] >= 128 {
                    result.extend_from_slice(run);
                    continue;
                }
                ascii.clear();
                ascii.extend(run.iter().map(|&unit| char::from(unit as u8)));
                escaped.clear();
                // A dash before a wide character is not a lone dash.
                if result.is_empty() && (ascii != "-" || units.len() == 1) {
                    serialize_identifier(&ascii, &mut escaped).unwrap();
                } else {
                    cssparser::serialize_name(&ascii, &mut escaped).unwrap();
                }
                result.extend(escaped.encode_utf16());
            }
            return Ok(DOMString::from_code_units(&result));
        }
        let mut escaped = String::new();
        serialize_identifier(&ident.str(), &mut escaped).unwrap();
        Ok(DOMString::from(escaped))
    }

    /// <https://drafts.csswg.org/css-conditional/#dom-css-supports>
    fn Supports(win: &Window, property: DOMString, value: DOMString) -> bool {
        let mut decl = String::new();
        serialize_identifier(&property.str(), &mut decl).unwrap();
        decl.push_str(": ");
        decl.push_str(&value.str());
        let decl = Declaration(decl);
        let url_data = UrlExtraData(win.Document().url().get_arc());
        let context = parser_context_for_anonymous_content(
            CssRuleType::Style,
            ParsingMode::DEFAULT,
            &url_data,
        );
        decl.eval(&context)
    }

    /// <https://drafts.csswg.org/css-conditional/#dom-css-supports>
    fn Supports_(win: &Window, condition: DOMString) -> bool {
        let condition = condition.str();
        let mut input = ParserInput::new(&condition);
        let mut input = Parser::new(&mut input);
        let cond = match parse_condition_or_declaration(&mut input) {
            Ok(c) => c,
            Err(..) => return false,
        };

        let url_data = UrlExtraData(win.Document().url().get_arc());
        let context = parser_context_for_anonymous_content(
            CssRuleType::Style,
            ParsingMode::DEFAULT,
            &url_data,
        );
        cond.eval(&context)
    }

    /// <https://drafts.css-houdini.org/css-paint-api-1/#paint-worklet>
    fn PaintWorklet(cx: &mut JSContext, win: &Window) -> DomRoot<Worklet> {
        win.paint_worklet(cx)
    }

    /// <https://drafts.css-houdini.org/css-properties-values-api/#the-registerproperty-function>
    fn RegisterProperty(window: &Window, property_definition: &PropertyDefinition) -> Fallible<()> {
        use RegisterCustomPropertyResult::*;
        let result = window.layout_mut().stylist_mut().register_custom_property(
            &UrlExtraData(window.get_url().get_arc()),
            &property_definition.name.str(),
            &property_definition.syntax.str(),
            property_definition.inherits,
            property_definition
                .initialValue
                .as_ref()
                .map(|value| value.str())
                .as_deref(),
        );
        Err(match result {
            SuccessfullyRegistered => {
                // Registration changes initial values and inheritance even for
                // elements with no explicit custom property declarations.
                window.Document().invalidate_stylesheets();
                return Ok(());
            },
            InvalidName |
            InvalidSyntax |
            InvalidInitialValue |
            NoInitialValue |
            InitialValueNotComputationallyIndependent => Error::Syntax(None),
            AlreadyRegistered => Error::InvalidModification(None),
        })
    }
}
