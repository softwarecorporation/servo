/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/web-animations-1/#the-animatable-interface-mixin

interface mixin Animatable {
    [Throws, Pref="dom_web_animations_enabled"]
    Animation           animate(object? keyframes ,
                                optional (unrestricted double or KeyframeAnimationOptions) options = {});
    [Throws, Pref="dom_web_animations_enabled"]
    sequence<Animation> getAnimations(optional GetAnimationsOptions options = {});
};

enum TimelineRange { "none", "cover", "contain", "entry", "exit", "entry-crossing", "exit-crossing", "scroll" };

dictionary TimelineRangeOffset {
    TimelineRange rangeName = "none";
    CSSNumericValue offset;
};

dictionary KeyframeAnimationOptions : KeyframeEffectOptions {
    DOMString id = "";
    (DOMString or TimelineRangeOffset or CSSNumericValue) rangeStart;
    (DOMString or TimelineRangeOffset or CSSNumericValue) rangeEnd;
    AnimationTimeline? timeline;
};

dictionary GetAnimationsOptions {
    boolean subtree = false;
    CSSOMString? pseudoElement = null;
};
