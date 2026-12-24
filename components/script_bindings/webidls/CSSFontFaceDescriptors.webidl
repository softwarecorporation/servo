/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/css-fonts-5/#cssfontfacedescriptors
// Descriptors that are also properties (e.g. font-family) already have
// accessors on Servo's generated CSSStyleDeclaration partial interface.
[Exposed=Window]
interface CSSFontFaceDescriptors : CSSStyleDeclaration {
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString src;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString fontDisplay;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString font-display;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString unicodeRange;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString unicode-range;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString ascentOverride;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString ascent-override;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString descentOverride;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString descent-override;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString lineGapOverride;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString line-gap-override;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString sizeAdjust;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString size-adjust;
};
