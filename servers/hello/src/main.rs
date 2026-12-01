//! A tiny server used to test processes, channels and handle passing.
#![no_std]
#![no_main]

extern crate alloc;

use rt::{Bootstrap, println};

rt::entry!(main);

fn main(mut boot: Bootstrap) {
    let role = alloc::string::String::from(boot.config_str("role").unwrap_or("?"));
    let peer = boot.take("peer").expect("no peer channel");
    if role == "ping" {
        // Send a fresh channel to the peer, then talk over it.
        let (mine, theirs) = rt::channel().unwrap();
        rt::send(peer, b"here is a channel", &[theirs]).unwrap();
        for i in 0..3u32 {
            rt::send(mine, &i.to_le_bytes(), &[]).unwrap();
            let (reply, _) = rt::recv(mine).unwrap();
            println!("ping got {}", u32::from_le_bytes(reply[..4].try_into().unwrap()));
        }
        println!("ipc ok: messages and a transferred channel round-tripped");
    } else {
        let (msg, handles) = rt::recv(peer).unwrap();
        println!("pong received {:?} with {} handle(s)", core::str::from_utf8(&msg).unwrap(), handles.len());
        let ch = handles[0];
        loop {
            match rt::recv(ch) {
                Ok((data, _)) => {
                    let n = u32::from_le_bytes(data[..4].try_into().unwrap());
                    rt::send(ch, &(n * 10).to_le_bytes(), &[]).unwrap();
                }
                Err(e) => {
                    println!("pong: channel closed ({e:?}); exiting");
                    break;
                }
            }
        }
    }
}
