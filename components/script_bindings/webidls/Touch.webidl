/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/touch-events/#dictdef-touchinit
dictionary TouchInit {
    required long identifier;
    required EventTarget target;
    double clientX = 0;
    double clientY = 0;
    double screenX = 0;
    double screenY = 0;
    double pageX = 0;
    double pageY = 0;
    float radiusX = 0;
    float radiusY = 0;
    float rotationAngle = 0;
    float force = 0;
};

// https://w3c.github.io/touch-events/#idl-def-Touch
[Exposed=Window]
interface Touch {
    constructor(TouchInit touchInitDict);

    readonly    attribute long        identifier;
    readonly    attribute EventTarget target;
    readonly    attribute double      screenX;
    readonly    attribute double      screenY;
    readonly    attribute double      clientX;
    readonly    attribute double      clientY;
    readonly    attribute double      pageX;
    readonly    attribute double      pageY;
    readonly    attribute float       radiusX;
    readonly    attribute float       radiusY;
    readonly    attribute float       rotationAngle;
    readonly    attribute float       force;
};
