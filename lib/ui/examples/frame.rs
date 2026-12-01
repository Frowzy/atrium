//! Renders a sample Atrium frame to a PNG (host only).
use ui::*;

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "frame.png".into());
    let (w, h) = (1280usize, 800usize);
    let mut buf = vec![0u32; w * h];
    let mut s = gfx::Surface::new(&mut buf, w, h, w);
    let mut fonts = Fonts::for_screen(w as i32, h as i32);
    let model = Model {
        workstreams: vec!["Spark".into(), "Lisbon trip".into()],
        active: 0,
        clock: "00:12 UTC".into(),
        messages: vec![
            Message { speaker: Speaker::Claude, text: "Hi, I'm Claude. This is Atrium M0 “Spark”: every pixel here was drawn by code written from scratch, from the bootloader up.".into() },
            Message { speaker: Speaker::You, text: "what can you do yet?".into() },
            Message { speaker: Speaker::Claude, text: "Not much — Keel just booted. Next come a kernel core, a network stack and TLS, and then we can really talk.".into() },
        ],
        cards: vec![Card { title: "Keel".into(), rows: vec![("CPUs".into(), "4".into()), ("Memory".into(), "2,047 MiB".into()), ("Display".into(), "1280×800".into())], ..Default::default() }],
        prompt: "hello".into(),
        cursor: 5,
        prompt_focused: true,
        placeholder: "ask anything, or type @ to reference something…".into(),
        seal_grants: "Claude may: nothing yet · network: offline".into(),
        seal_status: "0 tasks".into(),
        streaming: true,
        ..Default::default()
    };
    render(&model, &mut fonts, &mut s);
    std::fs::write(&out, gfx::png::encode_rgb(w, h, &buf, w)).unwrap();
    println!("wrote {out}");
}
