use std::io;
use std::os::fd::{FromRawFd, OwnedFd};

use fleetpods::audio::queue;
use fleetpods::linux::control::ControlLink;

fn seqpacket_pair() -> (OwnedFd, OwnedFd) {
    let mut fds = [-1i32; 2];
    let rc = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    assert_eq!(rc, 0, "socketpair(AF_UNIX, SOCK_SEQPACKET) failed: {}", io::Error::last_os_error());
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

#[test]
fn control_link_preserves_seqpacket_boundaries_handles_eagain_and_closes_on_eof() {
    let (a, b) = seqpacket_pair();
    let mut left = ControlLink::from_open_fd(a);
    let mut right = ControlLink::from_open_fd(b);
    let initial_id = left.identity().expect("open identity");

    // Empty nonblocking read returns Ok(empty), leaving link open.
    assert!(left.read_packets().unwrap().is_empty());
    assert!(left.is_open());

    // Two distinct packets sent back-to-back must arrive as two distinct frames (SEQPACKET).
    right.send(&[0x04, 0x00, 0x04, 0x00, 0x01]).unwrap();
    right.send(&[0x04, 0x00, 0x04, 0x00, 0x02, 0x03]).unwrap();

    let packets = left.read_packets().unwrap();
    assert_eq!(
        packets,
        vec![vec![0x04, 0x00, 0x04, 0x00, 0x01], vec![0x04, 0x00, 0x04, 0x00, 0x02, 0x03]]
    );
    assert!(left.is_open());

    // Closing peer must surface UnexpectedEof, close the link, and reject subsequent send().
    right.close();
    let err = left.read_packets().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    assert!(!left.is_open());
    assert!(left.identity().is_none());
    assert_ne!(Some(initial_id), left.identity());

    let send_err = left.send(&[1, 2, 3]).unwrap_err();
    assert_eq!(send_err.kind(), io::ErrorKind::NotConnected);
}

#[test]
fn mic_spsc_queue_transfers_frames_across_os_threads_without_tearing() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (mut tx, mut rx) = queue::spsc();
    let done = AtomicBool::new(false);
    let count = 400usize;
    std::thread::scope(|s| {
        let done_ref = &done;
        s.spawn(move || {
            for i in 1..=count {
                let frame = [i as f32; 64];
                while !tx.push(&frame) {
                    std::thread::yield_now();
                }
            }
            done_ref.store(true, Ordering::Release);
        });

        let mut received = 0usize;
        let mut buf = [0.0f32; 64];
        loop {
            let n = rx.pop(&mut buf);
            if n > 0 {
                assert_eq!(n, 64, "each SPSC frame must be read whole");
                let first = buf[0];
                assert!(buf.iter().all(|&v| v == first), "torn frame detected across threads");
                received += 1;
            } else if done.load(Ordering::Acquire) {
                break;
            } else {
                std::thread::yield_now();
            }
        }
        assert_eq!(received, count, "every pushed frame must arrive intact across threads");
    });
}
