/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/css-fonts-5/#cssfontfacedescriptors
[Exposed=Window]
interface CSSFontFaceDescriptors : CSSStyleDeclaration {
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString src;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString fontFamily;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString font-family;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString fontStyle;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString font-style;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString fontWeight;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString font-weight;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString fontStretch;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString font-stretch;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString fontFeatureSettings;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString font-feature-settings;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString fontVariationSettings;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString font-variation-settings;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString fontLanguageOverride;
  [SetterThrows] attribute [LegacyNullToEmptyString] DOMString font-language-override;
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
