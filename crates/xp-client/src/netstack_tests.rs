use super::*;
use smoltcp::wire::IpProtocol;
use std::collections::VecDeque;

#[test]
fn ring_wraps_without_losing_bytes() {
    let mut ring = Ring::new(8);
    assert_eq!(ring.push(b"abcdef"), 6);
    let mut out = [0u8; 4];
    assert_eq!(ring.pop_into(&mut out), 4);
    assert_eq!(&out, b"abcd");
    assert_eq!(ring.push(b"ghij"), 4);
    assert_eq!(ring.push(b"klm"), 2);
    let mut rest = [0u8; 8];
    assert_eq!(ring.pop_into(&mut rest), 8);
    assert_eq!(&rest, b"efghijkl");
}

#[test]
fn ring_matches_model_under_random_ops() {
    let mut ring = Ring::new(8);
    let mut model: VecDeque<u8> = VecDeque::new();
    let mut seed = 0x1234_5678u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 33) as usize
    };
    for _ in 0..20_000 {
        match next() % 3 {
            0 => {
                let len = next() % 12;
                let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
                let copied = ring.push(&data);
                let expected = len.min(8 - model.len());
                assert_eq!(copied, expected);
                for byte in &data[..copied] {
                    model.push_back(*byte);
                }
            }
            1 => {
                let mut out = [0u8; 12];
                let n = ring.pop_into(&mut out);
                let expected = model.len().min(out.len());
                assert_eq!(n, expected);
                for byte in &out[..n] {
                    assert_eq!(*byte, model.pop_front().unwrap());
                }
            }
            _ => {
                let peek = ring.peek().to_vec();
                let expected = model.len().min(8 - ring.head);
                assert_eq!(peek.len(), expected.min(model.len()));
                for (i, byte) in peek.iter().enumerate() {
                    assert_eq!(*byte, model[i]);
                }
                let n = next() % (peek.len() + 1);
                ring.consume(n);
                for _ in 0..n {
                    model.pop_front();
                }
            }
        }
        assert_eq!(ring.len, model.len());
    }
}

#[test]
fn sniff_accepts_bare_syn() {
    // Minimal IPv4 + TCP SYN to port 443, no payload.
    let mut packet = vec![0u8; 40];
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&40u16.to_be_bytes());
    packet[8] = 64;
    packet[9] = u8::from(IpProtocol::Tcp);
    packet[12..16].copy_from_slice(&[192, 168, 1, 2]);
    packet[16..20].copy_from_slice(&[93, 184, 216, 34]);
    packet[20..22].copy_from_slice(&40000u16.to_be_bytes());
    packet[22..24].copy_from_slice(&443u16.to_be_bytes());
    packet[32] = 0x50;
    packet[33] = 0x02; // SYN
    assert_eq!(sniff_tcp(&packet), Some((443, true)));
    packet[33] = 0x12; // SYN + ACK
    assert_eq!(sniff_tcp(&packet), Some((443, false)));
}

#[test]
fn tunnel_shutdown_does_not_mark_flow_task_done() {
    let shared = Arc::new(ConnShared::new(4096, Arc::new(Notify::new())));
    let stream = StackStream {
        shared: shared.clone(),
    };
    stream.shutdown();
    assert!(shared.app_closed.load(Ordering::Acquire));
    assert!(!shared.flow_done.load(Ordering::Acquire));
}
