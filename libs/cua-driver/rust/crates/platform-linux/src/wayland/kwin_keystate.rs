// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Lock/modifier key state stub. The optional KDE `org_kde_kwin_keystate`
//! protocol (LGPL-2.1-or-later) is intentionally omitted for Apache license
//! compliance; callers treat `None` as compositor-unreported lock state.

/// The key states that change what a typing key produces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LockKeys {
    pub caps: bool,
    pub num: bool,
    /// A modifier key, Caps Lock or Num Lock included, is held or latched.
    pub modifier_held: bool,
}

pub(super) fn lock_keys() -> Option<LockKeys> {
    None
}
