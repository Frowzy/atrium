//! weftrun: one Weft skill in an address space of its own (DESIGN.md §5.9).
//!
//! The broker starts a fresh weftrun for every run. It holds exactly one
//! capability, the channel it was started with: no Vault, no devices, no
//! other servers. It compiles the skill to machine code, has Keel map that
//! code read+execute (never writable), and runs it. Every Vault read goes
//! back over the channel to the broker, which answers only within the
//! capabilities the skill's parameters name. The result goes back the same
//! way, and the process ends.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use proto::skill as t;
use rt::{Bootstrap, Handle};
use weft::{Error, Host, Obj, Pos, wire};

rt::entry!(main);

/// The Vault, as far as the broker lets this skill see it.
struct Broker {
    ch: Handle,
    today: String,
}

impl Broker {
    fn ask(&self, msg: &[u8]) -> Result<alloc::vec::Vec<u8>, String> {
        rt::send(self.ch, msg, &[]).map_err(|_| String::from("the broker went away"))?;
        rt::recv(self.ch).map(|(m, _)| m).map_err(|_| String::from("the broker went away"))
    }
}

impl Host for Broker {
    fn find(&mut self, ty: &str, program: &str) -> Result<alloc::vec::Vec<Obj>, String> {
        let reply = self.ask(&proto::Writer::new(t::FIND).str(t::TYPE, ty).str(t::PROGRAM, program).finish())?;
        wire::read_objs(&reply)
    }
    fn content(&mut self, id: u64) -> Result<String, String> {
        let reply = self.ask(&proto::Writer::new(t::CONTENT).u64(t::ID, id).finish())?;
        wire::read_text(&reply)
    }
    fn today(&self) -> String {
        self.today.clone()
    }
    fn arg(&self, name: &str) -> Option<String> {
        let reply = self.ask(&proto::Writer::new(t::ARG).str(t::NAME, name).finish()).ok()?;
        wire::read_text(&reply).ok()
    }
}

fn stop(msg: &str) -> Result<weft::Outcome, Error> {
    Err(Error::new(Pos::default(), "runtime", msg, ""))
}

fn main(mut boot: Bootstrap) {
    let Some(ch) = boot.take("host") else { rt::exit(1) };
    let Ok((msg, _)) = rt::recv(ch) else { rt::exit(1) };
    let result = match wire::read_start(&msg) {
        None => stop("weftrun: a malformed start"),
        Some((src, today, limits)) => match weft::compile(&src) {
            Err(e) => Err(e),
            Ok(skill) => {
                let code = weft::native::compile(&skill);
                match rt::code_load(&code.bytes) {
                    Err(e) => stop(&alloc::format!("weftrun: Keel refused the code ({e:?})")),
                    Ok(exec) => {
                        let mut host = Broker { ch, today };
                        // SAFETY: `exec` holds `code.bytes`, made from `skill`.
                        unsafe { weft::native::run(&code, exec, &skill, &mut host, limits) }
                    }
                }
            }
        },
    };
    let _ = rt::send(ch, &wire::done(&result), &[]);
    rt::exit(0)
}
