# Atrium — M0 "Spark"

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
| `servers/conductor` | The Claude runtime: Prompt, conversation, warm TLS link, streaming Messages API |
| `xtask/` | Dev tool (never ships): build the ESP, boot QEMU, scripted QMP typing, screenshots, mock API |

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

## Known limits (M0)

ECDSA certificates, HelloRetryRequest and HTTP/2 are not implemented yet; no IOMMU
programming; kernel performs init's wiring; one question at a time; full-frame
redraws; US keyboard layout only. See DESIGN.md §10 for what comes next (M1 "Atrium").
