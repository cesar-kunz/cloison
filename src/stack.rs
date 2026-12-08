//! The native stack left on this thread, for code that recurses over its
//! input (the front end over a program's nesting) and for a run's limit
//! on the stack its calls may use: past the stack's [`floor`], its end
//! plus a reserve, it fails instead of overflowing.

use std::cell::Cell;

/// Stack kept free below the deepest check: more than the frames between
/// two checks use. A thread's reserve is the smaller of this and a quarter
/// of its stack ([`reserve`]).
pub(crate) const RESERVE: usize = 256 << 10;

/// The floor of a stack that isn't this thread's own, or of one whose
/// bounds aren't known: never low.
const UNKNOWN: usize = 1 + RESERVE;

thread_local! {
    /// This thread's stack, once found (zeros before): its floor, its
    /// end and its top.
    static STACK: Cell<[usize; 3]> = const { Cell::new([0; 3]) };
}

/// Stack a thread whose stack has `size` bytes keeps free below its
/// deepest check: [`RESERVE`], or on a smaller thread (a host's thread
/// pool's, musl's 128 KiB for threads it didn't start) a quarter of its
/// stack, so that the front end still compiles a program there.
fn reserve(size: usize) -> usize {
    RESERVE.min(size / 4)
}

/// This thread's stack: the lowest address checks let it reach (its end,
/// past its guard, plus its [`reserve`]), its end and its top; an empty
/// stack at [`UNKNOWN`] if its bounds aren't known (never low).
#[cold]
fn find_stack() -> [usize; 3] {
    let stack = match bounds() {
        Some((end, top)) => [end.saturating_add(reserve(top.saturating_sub(end))), end, top],
        None => [UNKNOWN, 0, 0],
    };
    STACK.with(|s| s.set(stack));
    stack
}

/// This thread's stack: its lowest usable address (above its guard) and
/// its highest.
fn bounds() -> Option<(usize, usize)> {
    unsafe {
        #[cfg(target_os = "macos")]
        {
            let t = libc::pthread_self();
            let top = libc::pthread_get_stackaddr_np(t) as usize;
            Some((top - libc::pthread_get_stacksize_np(t), top))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut attr: libc::pthread_attr_t = std::mem::zeroed();
            if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) != 0 {
                return None;
            }
            let (mut addr, mut size, mut guard) = (std::ptr::null_mut(), 0, 0);
            let got = libc::pthread_attr_getstack(&attr, &mut addr, &mut size) == 0;
            // (glibc since 2.27 leaves the guard out of the stack it gives;
            // older ones counted it in. Past it either way, as Rust's own
            // overflow handler assumes: at worst the guard twice.)
            libc::pthread_attr_getguardsize(&attr, &mut guard);
            libc::pthread_attr_destroy(&mut attr);
            if !got || addr.is_null() {
                return None;
            }
            let (end, top) = (addr as usize, addr as usize + size);
            #[cfg(target_env = "musl")]
            let end = main_thread_end(top).map_or(end, |e| e.min(end));
            Some(((end + guard).min(top), top))
        }
    }
}

/// On the main thread, the lowest address its stack, ending at `top`, may
/// grow to: musl's `pthread_getattr_np` gives the main thread's stack as
/// far as it is mapped so far (at the start, less than [`RESERVE`]: every
/// check failed), glibc's as far as `RLIMIT_STACK` lets it grow, which
/// the kernel keeps free below its top. (No limit: 8 MiB, Linux's usual.)
/// None on another thread, whose stack is as it was made.
#[cfg(target_env = "musl")]
fn main_thread_end(top: usize) -> Option<usize> {
    unsafe {
        if libc::getpid() as libc::c_long != libc::syscall(libc::SYS_gettid) {
            return None;
        }
        let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        let limit = match libc::getrlimit(libc::RLIMIT_STACK, &mut l) {
            0 if l.rlim_cur != libc::RLIM_INFINITY => l.rlim_cur as usize,
            _ => 8 << 20,
        };
        Some(top.saturating_sub(limit))
    }
}

/// The lowest address checks let the stack at `here` reach: this
/// thread's end plus its reserve (found once per thread), or, on a stack
/// that isn't the thread's own (a host's coroutine or fiber), [`UNKNOWN`]:
/// never low, as before the thread's bounds were looked at.
#[inline]
pub(crate) fn floor_at(here: usize) -> usize {
    let [floor, end, top] = match STACK.with(Cell::get) {
        [0, ..] => find_stack(),
        stack => stack,
    };
    if (end..=top).contains(&here) { floor } else { UNKNOWN }
}

/// The limit on the native stack for a budget of `bytes` from `here`:
/// `bytes` below it, but never past the stack's floor ([`floor_at`]). On a
/// thread with less stack left than that (a host's small thread), natives
/// keep part of what is left below the limit, up to
/// [`crate::interp::NATIVE_EXTRA`]: half of it at most.
#[inline]
pub(crate) fn limit(here: usize, bytes: usize) -> usize {
    let floor = floor_at(here);
    match here.saturating_sub(bytes) {
        limit if limit >= floor => limit,
        _ => floor + crate::interp::NATIVE_EXTRA.min(here.saturating_sub(floor) / 2),
    }
}

/// Whether less than `bytes` more than the reserve of this thread's stack
/// is left: for a recursion whose depth is known before it starts.
#[inline]
pub(crate) fn low_by(bytes: usize) -> bool {
    let here = 0u8;
    let here = &raw const here as usize;
    here.saturating_sub(bytes) < floor_at(here)
}

/// Whether less than the reserve of this thread's stack is left.
#[inline]
pub(crate) fn low() -> bool {
    let here = 0u8;
    let here = &raw const here as usize;
    here < floor_at(here)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stack that isn't the thread's own (a host's coroutine, here a
    /// buffer's addresses) is never low, and keeps the whole budget.
    #[test]
    fn another_stack_is_never_low() {
        let here = 0u8;
        let here = &raw const here as usize;
        assert!(floor_at(here) < here, "the thread's own stack has room");
        let other = vec![0u8; 1 << 20];
        let top = other.as_ptr() as usize + other.len();
        assert_eq!(floor_at(top), UNKNOWN);
        assert_eq!(limit(top, 512 << 10), top - (512 << 10));
    }
}
