use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use fleetpods::audio::mic as queue;
use fleetpods::linux::control::ControlLink;

#[test]
fn control_link_preserves_seqpacket_boundaries_handles_eagain_and_closes_on_eof() {
    let mut fds = [-1i32; 2];
    let rc = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    assert_eq!(rc, 0, "socketpair failed: {}", io::Error::last_os_error());
    let (mut left, mut right) = unsafe {
        (
            ControlLink::from_open_fd(OwnedFd::from_raw_fd(fds[0])),
            ControlLink::from_open_fd(OwnedFd::from_raw_fd(fds[1])),
        )
    };
    let initial_id = left.identity().expect("open identity");
    assert!(left.read_packets().unwrap().is_empty() && left.is_open());

    right.send(&[4, 0, 4, 0, 1]).unwrap();
    right.send(&[4, 0, 4, 0, 2, 3]).unwrap();
    assert_eq!(left.read_packets().unwrap(), vec![vec![4, 0, 4, 0, 1], vec![4, 0, 4, 0, 2, 3]]);

    right.close();
    assert_eq!(left.read_packets().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    assert!(!left.is_open() && left.identity().is_none() && Some(initial_id) != left.identity());
    assert_eq!(left.send(&[1, 2, 3]).unwrap_err().kind(), io::ErrorKind::NotConnected);
}

#[test]
fn mic_spsc_queue_transfers_frames_across_os_threads_without_tearing() {
    let (mut tx, mut rx) = queue::spsc();
    let (done, count) = (AtomicBool::new(false), 400usize);
    std::thread::scope(|s| {
        let done_ref = &done;
        s.spawn(move || {
            for i in 1..=count {
                while !tx.push(&[i as f32; 64]) {
                    std::thread::yield_now();
                }
            }
            done_ref.store(true, Ordering::Release);
        });
        let (mut received, mut buf) = (0usize, [0.0f32; 64]);
        loop {
            let n = rx.pop(&mut buf);
            if n > 0 {
                assert_eq!(n, 64);
                assert!(buf.iter().all(|&v| v == buf[0]));
                received += 1;
            } else if done.load(Ordering::Acquire) {
                break;
            } else {
                std::thread::yield_now();
            }
        }
        assert_eq!(received, count);
    });
}
