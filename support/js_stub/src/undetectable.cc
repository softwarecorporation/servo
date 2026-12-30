/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#include <v8-template.h>

extern "C" void rv8_mark_undetectable(v8::ObjectTemplate* target) noexcept {
    target->MarkAsUndetectable();
}
