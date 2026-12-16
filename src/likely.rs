use std::hint::cold_path;

#[inline(always)]
pub const fn likely(b: bool) -> bool {
    if !b {
        cold_path()
    }
    b
}

#[inline(always)]
pub const fn unlikely(b: bool) -> bool {
    if b {
        cold_path()
    }
    b
}
