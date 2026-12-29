// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Local seat lookup through systemd's synchronous, D-Bus-free sd-login API.
use nix::{libc, unistd::Uid};
use std::{
    ffi::{CStr, c_char, c_int},
    ptr,
};

#[link(name = "libsystemd.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn sd_seat_get_active(
        seat: *const c_char,
        session: *mut *mut c_char,
        uid: *mut libc::uid_t,
    ) -> c_int;
    fn sd_session_is_remote(session: *const c_char) -> c_int;
    fn sd_session_get_class(session: *const c_char, class: *mut *mut c_char) -> c_int;
}

pub(super) fn active_user() -> Option<Uid> {
    let mut session = ptr::null_mut();
    let mut class = ptr::null_mut();
    let mut uid = 0;
    // SAFETY: The output pointers are valid for each call. On success sd-login
    // returns owned C strings, freed here after their last use.
    unsafe {
        if sd_seat_get_active(c"seat0".as_ptr(), &mut session, &mut uid) < 0 {
            return None;
        }
        let local_user = uid != 0
            && sd_session_is_remote(session) == 0
            && sd_session_get_class(session, &mut class) >= 0;
        libc::free(session.cast());
        if !local_user {
            return None;
        }
        let user = matches!(
            CStr::from_ptr(class).to_bytes(),
            b"user" | b"user-early" | b"user-light" | b"user-early-light"
        );
        libc::free(class.cast());
        user.then_some(Uid::from_raw(uid))
    }
}
