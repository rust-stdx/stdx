//! Verifies the documented manual reseed workflow after `fork()`.

#![cfg(all(unix, not(target_os = "emscripten")))]

use random::{RngExt, TryRng, thread_rng};

fn read_exact(fd: libc::c_int, bytes: &mut [u8]) {
    let mut read = 0;
    while read < bytes.len() {
        let result = unsafe { libc::read(fd, bytes[read..].as_mut_ptr().cast(), bytes.len() - read) };
        assert!(result > 0, "read from the fork pipe failed");
        read += result as usize;
    }
}

#[test]
fn reseed_after_fork_produces_independent_streams() {
    // Initialize the forking thread's generator before `fork()` so the child
    // inherits real state that would otherwise be duplicated.
    let _ = thread_rng().random::<u64>();

    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe failed");

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");

    if pid == 0 {
        // Child: close the read end, reseed, and send one value to the parent.
        unsafe { libc::close(fds[0]) };

        if thread_rng().reseed().is_err() {
            unsafe { libc::_exit(2) };
        }

        let Ok(value) = thread_rng().try_next_u64() else {
            unsafe { libc::_exit(3) };
        };
        let bytes = value.to_ne_bytes();
        let written = unsafe { libc::write(fds[1], bytes.as_ptr().cast(), bytes.len()) };
        let status = if written == bytes.len() as isize { 0 } else { 4 };
        unsafe { libc::_exit(status) };
    }

    // Parent: close the write end, receive the child's value, then reseed
    // before generating its own value.
    unsafe { libc::close(fds[1]) };

    let mut child_bytes = [0u8; 8];
    read_exact(fds[0], &mut child_bytes);
    unsafe { libc::close(fds[0]) };

    thread_rng().reseed().expect("OS entropy is unavailable");
    let parent_value = thread_rng().random::<u64>();
    let child_value = u64::from_ne_bytes(child_bytes);

    assert_ne!(parent_value, child_value, "parent and child produced the same value");

    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid, "waitpid failed");
    assert!(libc::WIFEXITED(status), "child did not exit normally");
    assert_eq!(libc::WEXITSTATUS(status), 0, "child failed");
}
