# Atrium (M0 "Spark" and M1 "Atrium" built; real-model runs pending)

A Claude-first operating system for x86-64, written from scratch (see `DESIGN.md` for
the full design). M0 proves the thesis end to end: a machine running only Atrium's
own code boots, takes keyboard input, talks to the Claude API over its own TCP/IP and
TLS 1.3 stacks, and streams the answer onto a screen it draws itself.

No third-party crates: `cargo xtask provenance` fails the build if `Cargo.lock` lists
anything outside this workspace. The only external code in the image is Rust's
`core`/`alloc`, treated as part of the language (DESIGN.md §7).

## Layout

| Path | What it is |
|---|---|
| `ignition/` | UEFI loader: first frame, loads Keel + boot bundle, page tables, memory map, handoff |
| `keel/` | Capability microkernel: W^X paging, GDT/IDT, SMP (AP trampoline), APIC timer, preemptive scheduler, syscalls, handles, channels, memory/IRQ/PCI objects, ELF loader, ACPI, PCIe + MSI-X |
| `lib/rt` | User-space runtime: entry, heap, syscalls, channels, bootstrap capabilities |
| `lib/gfx`, `lib/ui` | Integer-only renderer, the original "Atrium Mono" stroke font, the Atrium frame |
| `lib/virtio` | Virtio 1.x PCI transport + split virtqueues (user space) |
| `lib/net` | Sans-IO TCP/IP: Ethernet, ARP, IPv4, ICMP echo, UDP, DHCP, DNS, TCP |
| `lib/crypto` | SHA-2, HMAC/HKDF, X25519, ChaCha20-Poly1305, AES-GCM (AES-NI + table-free fallback), RSA verify, HMAC-DRBG |
| `lib/x509`, `lib/tls` | DER/X.509/PEM + chain validation; TLS 1.3 client |
| `lib/web` | JSON, incremental HTTP/1.1 (chunked), Server-Sent Events |
| `servers/glass` | Owns the framebuffer, renders the frame from model updates |
| `servers/inputd` | virtio-input keyboard driver |
| `servers/netd` | virtio-net driver + the TCP/IP stack, socket service over a channel |
| `lib/vault`, `servers/vaultd` | Vault v1: log-structured, versioned objects with provenance, conflict-aware revert by cause, on virtio-blk |
| `lib/fat`, `lib/media`, `servers/mediad` | FAT12/16/32 reading and writing (checked with fsck.fat and mtools); what an imported file *is* (v1/v2 heuristics, model enrichment); import from the stick, and approved exports onto it |
| `lib/shell` | The shell core, sans-IO: the Vault query language, views, changesets, broker policy and journal, Reflex, apps (kept views with actions), Tasks (scheduled, budgeted, approved in the Seal), Claude's five tools |
| `lib/weft` | Weft, the language Claude writes skills in: lexer, parser, type checker, reference interpreter (exact decimals, fuel, capabilities as parameters), and a single-pass x86-64 compiler checked against it; see docs/m3.md |
| `servers/warden` | The broker: the only holder of the Vault channel. Runs the shell core, the delegation policy, taint and the effects journal; draws the Seal and canvas; receives the consent chord |
| `servers/weftrun` | One Weft skill per process: compiles it to native code, which Keel maps read+execute, and runs it holding only a channel to the broker |
| `servers/conductor` | The Claude runtime: Prompt, warm TLS link, streaming Messages API with the tool loop. No Vault capability: it asks the broker |
| `xtask/` | Dev tool (never ships): build the ESP, boot QEMU, scripted QMP typing, screenshots, mock API, corpus, **host simulator and benchmark** |
| `bench/` | 40 benchmark tasks and the generated results (see bench/README.md) |
| `docs/` | M1 and M2 plans, red-team, design alternatives, spikes |

## Build, run, test

Needs Rust stable with the `x86_64-unknown-uefi` and `x86_64-unknown-none` targets,
`qemu-system-x86` and `ovmf` (dev/test only).

```bash
cargo xtask test
```

```bash
cargo xtask run --mock --expect "Claude link ready" --type "hello" --expect "claude replied" --screenshot target/shots/demo.png
```

```bash
cargo xtask run --net --ca-file /etc/ssl/certs/ca-certificates.crt --api-key-env ANTHROPIC_API_KEY --expect "Claude link ready" --type "hello" --expect "claude replied"
```

Try an idea in seconds on Linux, with no QEMU (the same shell, Vault and import
code the servers run):

```bash
cargo xtask sim --png target/sim/screen.png "receipt where when in 2026-06..2026-08 | table date merchant amount | total amount" undo
```

Run the benchmark on the simulator, then in QEMU (checking the two agree line by line):

```bash
cargo xtask bench
```

```bash
cargo xtask bench --qemu
```

Crash Atrium partway through imports, with the Vault on NVMe, and check that it recovers:

```bash
cargo xtask powercut --nvme --rounds 8
```

`--interactive` keeps QEMU running; `--net` adds a virtio-net card (QEMU user
networking); `--ca-file`/`--api-key-*` pass dev-only blobs through QEMU fw_cfg — they
are never written into the image.

## M0 status

| Checkpoint | Result |
|---|---|
| 1. Boot | Ignition → Keel → frame on screen; ACPI, TSC, RTC read |
| 2. Kernel core | 4 CPUs, preemptive scheduler, user processes, channels with handle transfer; typing via virtio-input → inputd → conductor → glass |
| 3. Network | DHCP lease, DNS for api.anthropic.com, TCP connect |
| 4. TLS 1.3 | Handshake with the real api.anthropic.com from inside QEMU (chain + RSA-PSS verified); all three suites interoperate with OpenSSL |
| 5. Claude link | Full streaming path verified against the mock (two turns, keep-alive, append-only history incl. thinking signatures) and against the real API's auth layer (401 shown in the conversation). A live streamed answer needs an API key (see above). |

Host tests: 44 (crypto known-answer vectors from the RFCs/FIPS, RSA signatures from an
independent implementation, the real gateway certificate chain, TCP with packet loss,
DHCP, DNS, JSON/HTTP/SSE).

## M1 status
| Checkpoint | Result |
|---|---|
| 1. Vault v1 | Objects with versions and provenance; 200 power-cut trials; the conversation survives reboot |
| 2. Import | 500 files from a FAT stick in ~270 ms under one undoable cause |
| 2.5 Measurement | Messy corpus with ground truth; 40 tasks; modelled folder-and-apps baseline; host simulator; QEMU harness with **39/39 results identical** to the simulator |
| 3. Broker | Changes are atomic and journaled in the same commit; the warden server holds the Vault; taint; Ctrl+Alt+Enter consent chord that bypasses the conductor; journal and undo survive reboot; v2 import in mediad. QEMU harness **39/39 identical** to the simulator |
| 4. Lenses | "Keep this" makes a lens (a saved, live view) that comes back after reboot with no model call; in-place note editor (Tab, type, Esc saves an undoable revision); `\| read` plus multi-statement changes for per-item work; habit streaks. QEMU harness **60/60 identical** |
| 5. Seal | The Seal shows the exact per-object effect before you approve; "history" scrubs the timeline by keyboard (←/→, Enter undoes or redoes, Esc); redo survives reboot. QEMU harness **69/69 identical** |
| 6. Workstreams + Reflex | Workstreams with their own canvas, conversation, undo and policy (policy changes need the chord); Reflex learns phrasings as templates and keeps them; every typed request tries Reflex before Claude. QEMU harness **85/85 identical** |

Headline (bench/results.md, 51 tasks, oracle programs, KLM times):
- Atrium takes ~1.4 steps and ~16 s per task against ~25 steps and ~32 s.
- With the shipped import it gets **34 of 51 right against 33** for folders.
- With ideal enrichment it gets 47.
- Every change undoes exactly.
- There were 2 Seal prompts in 51 tasks.
- 8 tasks ran with no model call.
- Claude's own accuracy is still unmeasured (no API key).

The spikes in docs/spikes/ explain what that means.

## M2 status (docs/m2.md)
| Checkpoint | Result |
|---|---|
| 1. Export | `export <query>` copies objects onto the USB stick under `Atrium export/`. It always needs the Seal and is journaled as external (it can't be undone, and the timeline says so). After the QEMU run, the harness reads the stick back with mtools and checks it with fsck.fat |
| 2. Encryption | The Vault seals every record with AES-256-GCM under a key derived (PBKDF2) from a passphrase typed into the Seal: keys go keyboard → broker, never to the conductor or Claude. In QEMU, neither the conversation nor the passphrase appears on the disk image or in the log (`cargo xtask run --encrypt`) |
| 3. NVMe | A minimal NVMe driver (`lib/nvme`: one polled queue pair, PRP lists) holds the Vault when the machine has an NVMe drive. In QEMU's NVMe model the whole benchmark matches the simulator (`cargo xtask bench --qemu --nvme`), and encryption works unchanged. `cargo xtask powercut --nvme` kills QEMU partway through imports: every time, the Vault reopened with exactly what was committed before the cut and took new writes |
| 4. USB | An xHCI driver (`usbd`, with host-tested `lib/usb`) runs USB keyboards and sticks, with hot-plug. Keys go through inputd like any keyboard. Blocks go to mediad, which still parses FAT in its own process. The benchmark typed entirely on a USB keyboard matches the simulator, 87 of 87, and the export lands on the USB stick (`cargo xtask bench --qemu --usb`). Keyboards plugged in after startup can type but can't approve |
| 5. Network card | An Intel igb-family driver (`lib/igb`: the 82576 in QEMU, plus the I210 and I225/I226) sits under netd's TCP/IP stack. With no virtio device on the main path (Intel card, USB keyboard and stick, Vault on NVMe), the benchmark matches the simulator, 87 of 87 (`cargo xtask bench --qemu --usb --nvme --nic igb`) |
| 6a. Power | Our own AML interpreter (`lib/aml`), tested against iasl-compiled tables and QEMU's own firmware code, runs in a Keel thread. The power button shuts down cleanly (S5) with everything already in the Vault. Closing the lid turns the screen off (`cargo xtask run --lid closed`) |
| 6b. A/B images | A GPT system disk with two slots for Ed25519-signed images (our own Ed25519, RFC 8032 vectors). Ignition checks the signature and hash, gives a new image three tries until the running system confirms it, and otherwise rolls back. Updates come from a USB stick, verified by the broker and approved with the chord (`cargo xtask abtest`: 7 scenarios, 15 boots, virtio and NVMe) |
| 6c. TPM | Measured boot: the firmware and Ignition into PCRs 0–7, the image into PCR 9. A TPM 2.0 client (`lib/tpm`, checked against swtpm) seals the Vault's key to the firmware and boot loader, with the passphrase as the TPM's own authorization, so wrong guesses are counted by the TPM. A recovery key is shown once. A swapped boot loader or another machine needs the recovery key (`cargo xtask tpmtest`) |
| 7. Laptops and hubs | The built-in keyboard of most laptops (an i8042 PS/2 controller): Keel gives inputd only the controller's two I/O ports and IRQ 1, as capabilities. Its Set 1 decoder is host-tested. The benchmark typed on the PS/2 keyboard alone matches the simulator, 87 of 87 (`cargo xtask bench --qemu --keyboard ps2`). USB hubs (up to five tiers; two tested), with hot-plug behind them: the keyboard behind a hub and the stick behind a nested one (`cargo xtask run --usb --hub --media`) |

**M2 is complete in QEMU.** With no virtio device on its main path, the benchmark matches the simulator, 87 of 87, and the same holds on a PS/2 keyboard and behind USB hubs. What remains for a daily machine is real hardware and the real model (an API key).

## Known limits (M0)

ECDSA certificates, HelloRetryRequest and HTTP/2 are not implemented yet; no IOMMU
programming; kernel performs init's wiring; one question at a time; full-frame
redraws; US keyboard layout only. See DESIGN.md §10 for what comes next (M1 "Atrium").
