/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.css-houdini.org/css-typed-om-1/#numeric-objects
typedef (double or CSSNumericValue) CSSNumberish;

enum CSSNumericBaseType {
    "length", "angle", "time", "frequency", "resolution", "flex", "percent"
};

dictionary CSSNumericType {
    long length;
    long angle;
    long time;
    long frequency;
    long resolution;
    long flex;
    long percent;
    CSSNumericBaseType percentHint;
};

// Simple unit values for Web Animations. CSS math objects are not implemented.
[Exposed=Window, Pref="dom_web_animations_enabled"]
interface CSSNumericValue : CSSStyleValue {
    [Throws] static CSSNumericValue parse(USVString cssText);
    [Throws] CSSUnitValue to(USVString unit);
    CSSNumericType type();
};
