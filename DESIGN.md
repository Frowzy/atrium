# Atrium: a Claude-first operating system for x86-64
*Ideation report · codename "Atrium" · Nov 2026*

## Context

You asked for open-ended ideation on an OS where Claude is the main interface. The constraints: x86, every layer from bootloader to desktop (GPU drivers included) written new by AI, no open-source code reused, the fastest languages available, and no filesystem the user touches, with everything reached through Claude. This document is the report back: what it feels like, how each layer is built, how I read the parts of the brief that were open, the risks, and a staged roadmap. The working directory is empty, so this is a greenfield design. If you approve, the first build step is milestone **M0 "Spark"** (section 13): boot in QEMU, type a question, and watch Claude's answer stream onto a screen drawn entirely by our own code.

## 1. The thesis

Today's operating systems are built around files and apps, with an assistant added on top. Atrium inverts that. The person deals in *intents* and *things* ("the lease", "photos from Sam's birthday"). The kernel deals in *capabilities*. Claude translates between the two. Three properties make it safe to give an AI that much power:

1. **Everything is reversible.** Storage is versioned, and every change is journaled with what caused it. "Undo what you did to my photos this morning" always works.
2. **The screen is legible by construction.** All UI is a semantic tree that Claude generates and can read back. Claude never guesses from pixels, and accessibility comes for free.
3. **Trust lives below the model.** Claude proposes and the kernel enforces capabilities. Anything irreversible or external is confirmed in UI that only the compositor draws. Claude can't draw there or click there.

One rule makes it feel fast despite a cloud model: **never make the person wait on the network for something the machine already knows.**

## 2. What it feels like

**First boot.** In under a second from firmware handoff, a warm, empty screen shows one line: *"Hi, I'm Claude. Let's set things up."* Setup is a conversation: language, keyboard, network (Ethernet configures itself), API sign-in, and a disk-encryption passphrase. The passphrase is typed into the Seal, so Claude never sees it.

**The Atrium** is the only "desktop":

```
┌─────────────────────────────────────────────────────────────────────────────┐
│ • Lisbon trip   • Q3 taxes   • Novel draft   +                        14:02 │  workstreams
├─────────────────────────────────────────────────────────────────────────────┤
│  you     pull together everything for the Lisbon trip                       │
│  claude  Here's the trip. Heads up: your flight moved 40 min earlier.       │
│  ┌─ Itinerary ────────────────────┐  ┌─ Photos · 212 ──────────────────┐    │  Surfaces: native,
│  │ Mar 12  Flight -> LIS   07:35  │  │ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣   │    │  live, bound to
│  │ Mar 12  Casa Alfama check-in   │  │ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣ ▣   │    │  Vault objects
│  │ Mar 14  Sintra day trip        │  └─────────────────────────────────┘    │
│  └────────────────────────────────┘  ┌─ Expenses ──────────────────────┐    │
│                                      │ €1,284 · 3 receipts missing     │    │
│                                      └─────────────────────────────────┘    │
│                                                                             │
├─────────────────────────────────────────────────────────────────────────────┤
│  ›  ask anything, or type @ to reference something…                      ⏎  │  the Prompt
├─────────────────────────────────────────────────────────────────────────────┤
│  ◆ SEAL  Claude may: read Vault · edit this workstream   2 tasks     [undo] │  trusted strip (compositor-only)
└─────────────────────────────────────────────────────────────────────────────┘
```

- **You ask and Claude composes.** Answers are more than text. Claude places *Surfaces* on the canvas: an itinerary, a photo grid, an editable table. They are native UI, rendered at full speed and bound to live data, so new photos appear without asking again.
- **You still touch things directly.** You type in a document Surface like any editor, drag a photo chip into the Prompt, and sort a table by its header. Claude finds and arranges things, but it doesn't stand between you and every keystroke.
- **Apps are generated, and they're yours.** "Make me a habit tracker" yields a new object type, a Surface and, if needed, a small Weft program. Pin it and it stays. Change it by asking ("add a streak counter"), and roll it back like any other versioned object.
- **References are chips, not paths.** Everything Claude mentions appears as a chip. Hovering shows a preview, where it came from, and its versions. Typing `@` opens a local fuzzy picker that is instant and works offline.
- **Background work is visible.** "Every Friday, pull receipts from my email into Q3 taxes" becomes a *Task* with a schedule, a budget and scoped permissions, shown in the Seal strip.
- **Consent can't be faked.** When Claude wants to send, pay, permanently delete or share private data, the Seal shows the exact effect ("Send 'Q3 summary' to 3 recipients…") and requires a physical key chord.
- **It still works offline.** The *Reflex* layer keeps switching, `@`-search, editing, undo, settings, and every pinned app and skill working, because all of those are local. Requests to Claude wait in a queue marked "sends when online".

## 3. Concepts (what replaces what)

| Atrium concept | What it is | Replaces |
|---|---|---|
| **Atrium** | The one full-screen home: conversation plus canvas | Desktop, launcher, window manager |
| **Prompt** | Always-present input: text and `@` chips (voice later) | Search bar, run dialog, terminal |
| **Surface** | Native UI that Claude generates as a declarative tree, bound to Vault data | Apps, windows, dialogs |
| **Workstream** | Persistent context for one goal: conversation, surfaces, tasks, grants | Windows, virtual desktops, projects |
| **Vault object** | Typed, versioned, content-addressed item with relations and provenance | Files and folders |
| **Chip** | Visible handle to an object, usable anywhere | File paths, icons, open/save dialogs |
| **Skill** | Small sandboxed program Claude writes in **Weft**, compiled on the device | Scripts, small apps, plugins |
| **Task** | Background agent with a schedule, token/$ budget and capability grant | Daemons, cron, background apps |
| **Seal** | Trusted strip owned by the compositor, plus a secure key chord | UAC/sudo prompts, password dialogs |
| **Reflex** | Local, deterministic intent layer: under 16 ms, works offline | Shortcuts, settings panes |
| **Ledger** | Local, encrypted log of every byte sent to the cloud | Nothing (new) |

**There is no filesystem anywhere in the OS.** It isn't hidden; there is no path namespace even internally. FAT/exFAT exist only as import/export codecs for foreign media such as USB sticks and SD cards. The one unavoidable exception is the UEFI System Partition: the firmware requires it to be FAT, and it holds only the bootloader.

## 4. Architecture

```
          Claude API — Messages · streaming · caching · web search/fetch · MCP · Files · Batches
                                         ▲  TLS 1.3 · HTTP/2 · SSE
┌────────────────────────────────────────┼─────────────────────────────────────────┐
│ Atrium shell — Prompt · Workstreams · Canvas · Seal strip                        │
├─────────────────────────────────────────────┬────────────────────────────────────┤
│ Surfaces runtime (layout, widgets, a11y)    │ Reflex (local intents, @-search)   │
├──────────────────────────────┬──────────────┴────────────────────────────────────┤
│ Conductor (Claude runtime)   │ Weft runtime: Claude-written skills, native code, │
│ context · tools · policy ·   │ each in its own sandboxed address space           │
│ routing · tasks · Ledger     │                                                   │
├───────────────┬──────────────┴───────────┬───────────────────────────────────────┤
│ Vault         │ Net: TCP/IP · TLS 1.3 ·  │ Glass: compositor · vector raster ·   │
│ objects·index │ HTTP/2 · SSE · JSON      │ text shaping · codecs · GPU kernels   │
│ journal·crypto│                          │                                       │
├───────────────┴──────────────────────────┴───────────────────────────────────────┤
│ User-space drivers, DMA-fenced by IOMMU, restartable:                            │
│ NVMe · xHCI/HID/MSC/CDC · NIC · Intel Xe · HDA · TPM · ACPI/AML · virtio         │
├──────────────────────────────────────────────────────────────────────────────────┤
│ Keel microkernel: capabilities · address spaces · threads · IPC + shared rings · │
│ interrupts→notifications · IOMMU · per-core deadline scheduler                   │
├──────────────────────────────────────────────────────────────────────────────────┤
│ Ignition: UEFI loader · Ed25519 image check · TPM measured boot · A/B rollback   │
└──────────────────────────────────────────────────────────────────────────────────┘
```

## 5. Layer by layer

### 5.1 Ignition (bootloader)
- UEFI-only and x86-64-only, which covers essentially every PC since about 2012. It is a UEFI application written in Rust, with a small assembly trampoline.
- Boot sequence:
  1. Paint the first frame through the GOP framebuffer within about 100 ms.
  2. Read the memory map, ACPI RSDP and SMBIOS.
  3. Read the active A/B system image from a raw GPT partition through firmware BlockIO (no filesystem involved).
  4. Verify its Ed25519 signature and extend the TPM PCRs.
  5. Build the page tables, call `ExitBootServices`, and enter Keel with a boot-info block.
- A/B images keep boot counters in a UEFI variable, so a failed boot rolls back automatically.
- Secure Boot can't use shim, because shim is open source. Instead, the installer walks the person through enrolling Atrium's key in firmware setup.

### 5.2 Keel (kernel)
- **A capability microkernel** in Rust, targeting about 25k lines. Only what must be privileged lives here:
  - address spaces, PCID-tagged so IPC doesn't flush the TLB
  - threads, capability tables and IPC
  - interrupt routing and the IOMMU (VT-d / AMD-Vi)
  - TSC-deadline timers and SMP (x2APIC)
- **No ambient authority and no global names.** There are no paths, and PIDs carry no authority. Code can touch only what it holds a capability for, which is "no filesystem" enforced at the kernel level.
- **IPC** has two paths. Small calls use a register-passing fastpath. Bulk data uses shared-memory rings with doorbells, in the style of io_uring, so NVMe, NIC and GPU traffic is zero-copy.
- **The scheduler** keeps per-core run queues in three classes:
  - *Deadline:* input → compositor → scanout, scheduled against vblank with input sampled as late as possible.
  - *Interactive:* the Conductor and Surfaces.
  - *Background:* indexing and Tasks.
- **Hardening** includes SMEP/SMAP/UMIP, CET shadow stacks and IBT, PKS/PKU, and W^X everywhere. Drivers run in user space behind the IOMMU. A crashed driver is restarted from clean state, with a device reset, in under 100 ms.
- The syscall surface is about 30 calls. Capability and IPC invariants are written down and model-checked.

### 5.3 Hardware strategy: narrow and deep
| Tier | Target | Drivers |
|---|---|---|
| 0: dev/CI | QEMU/KVM | virtio blk/net/gpu/input/rng/console (from the published OASIS spec) |
| 1: reference | One Intel mini-PC, then one Intel laptop | PCIe/MSI-X; ACPI plus **our own AML interpreter** (power button, lid, battery, sleep, thermal); NVMe with one queue per core; xHCI plus USB HID; I2C-HID touchpads; Intel I225/I226 2.5GbE; HDA audio; TPM 2.0 CRB; RTC/HPET; Intel Xe display and GPU |
| 2 | Broader hardware | AMD Ryzen with RDNA iGPU, Realtek NICs, Intel Wi-Fi with a WPA2/3 supplicant, Bluetooth HID |

- **USB class drivers give the most compatibility per line of code.**
  - HID covers every keyboard and mouse.
  - Mass Storage (BOT/UAS) covers import and export.
  - CDC-NCM/ECM covers USB-Ethernet dongles and phone tethering, which provides networking before Wi-Fi exists.
- **There will be graphics drivers, in two stages.** Stage A runs on every machine: the UEFI framebuffer plus a fast CPU renderer. Stage B is a native Intel Xe driver written from Intel's public Programmer Reference Manuals, which are documentation, not code.

### 5.4 Network and the Claude link
- **Our own network stack:** Ethernet, ARP/NDP, IPv4/IPv6, DHCP/SLAAC, DNS, UDP, and TCP with SACK, window scaling and BBR-style congestion control. QUIC comes later.
- **TLS 1.3 only:**
  - Key exchange: X25519, plus the hybrid post-quantum X25519MLKEM768.
  - Ciphers: AES-GCM and ChaCha20-Poly1305.
  - Certificate verification: ECDSA P-256/P-384, RSA-PSS/PKCS#1 and Ed25519, with X.509 path validation against a shipped root store.
  - Hot paths are hand-written assembly (AES-NI/VAES, VPCLMULQDQ GHASH, SHA-NI, AVX2 ChaCha). CI timing tests check that they run in constant time.
- **On top of TLS:** HTTP/1.1, HTTP/2 with HPACK, SSE, and a SIMD JSON parser with an incremental, tolerant mode for streamed tool inputs.
- **The Claude link** is a warm, persistent HTTP/2 connection opened at boot, with TLS session resumption. When the Prompt gets focus, the Conductor pre-warms the prompt cache with a `max_tokens: 0` request. The target for OS overhead before a request hits the wire is under 3 ms.

### 5.5 Vault: storage without a filesystem
- **On disk** it is a log-structured, copy-on-write object store that drives NVMe queues directly, with no block layer and no POSIX.
  - Chunks are content-defined and addressed by BLAKE3 (our AVX-512 implementation). Dedup is what makes "keep every version" cheap.
  - Each chunk uses authenticated encryption. Keys are sealed to the TPM PCRs and the passphrase, and the "local-only" sensitivity class has its own key.
- **Object fields:**
  - id, type, version chain, content chunks, typed props, relations
  - provenance: user, Claude turn, skill, task or import
  - sensitivity: normal, private or local-only
  - enrichment, written by Claude
- **Types:** built-ins (document, image, audio, video, PDF, message, contact, event, place, note, dataset, code, conversation, surface, skill, task, policy, memory), plus schemas Claude defines on request, such as `HabitEntry`.
- **Indexes are all local:**
  - B+trees on props and time
  - a full-text inverted index plus a trigram index for fuzzy `@`
  - graph adjacency and geo
  - perceptual hashes for near-duplicate photos
- **Queries:** Claude sends a small typed query through `vault.query`, for example `type:photo taken:2026-03-12..18 near:"Lisbon" order:taken`, and a local planner executes it.
- **The journal** stamps every change with actor, workstream and turn. That is what powers undo-by-cause, time travel, and "how did this doc change?".
- **Enrichment:** on import, Claude Haiku 5.5 writes a description, entities, dates, places, OCR text and tags for each object. Bulk imports go through the Batches API at half price. These props are marked as Claude-authored, and they make plain local search semantic. The cost is roughly $1–3 per 10,000 photos. Local-only objects are never sent; they are indexed from local signals such as EXIF, size and date.
- **Claude sees cards, not contents.** It gets compact object cards (id, type, title, summary, key props) and calls `vault.read` only when it needs the content. That keeps context small and private.
- **Files still exist only at the edges:** USB/SD import and export (our FAT32/exFAT codec, written from Microsoft's published exFAT spec), connector attachments and web downloads. Import turns files into objects. Export has Claude produce sensibly named files.

### 5.6 Glass: graphics
- **The compositor** keeps a retained layer tree with damage tracking, schedules frames against vblank deadlines, and samples input late.
- **Stage A (any machine):** a tiled, multi-core AVX2/AVX-512 vector rasterizer with analytic-coverage antialiasing, writing to the GOP framebuffer with write-combining. With damage tracking, 4K at 60 Hz is realistic for UI.
- **Stage B (Intel Xe):**
  - Our own display-engine driver: modesetting, multiple monitors, 120 Hz, and hardware planes. The cursor and **the Seal each get their own plane**, which only the compositor controls.
  - GPU compositing through about twelve **hand-written Xe-ISA kernels** (composite, blend, blur, gradient, glyph atlas, scale, color convert).
  - **No shader compiler is needed.** Apps never ship shaders, because UI arrives as declarative trees.
- **Text:** our own OpenType parser and outline rasterizer (subpixel positioning, stem darkening, no hinting VM), GSUB/GPOS shaping, bidi (UAX #9), line breaking (UAX #14) and COLRv1 emoji. Scripts arrive in stages: Latin/Greek/Cyrillic, then Hebrew/Arabic, then Indic, then CJK.
- **Codecs, all ours:** PNG, JPEG, GIF and WebP first, AVIF later. H.264/HEVC come later through the GPU media engine; patent licensing is flagged as a risk.

### 5.7 Surfaces: generated UI
Claude calls `surface.show` with a compact declarative tree. The runtime lays it out with flex/grid constraints, using a native widget set:
- text and a rich-text editor
- lists, virtualized tables and image grids
- forms, charts and timelines
- a media player and a code editor

Data binds live to Vault queries. Actions call skills, call Claude, or go through the Seal.

```
surface "Lisbon trip" {
  row {
    card "Itinerary" { list query(type:event workstream:this order:start) {
        item { text $.start:date("MMM d"); text $.title; chip $ } } }
    card "Photos" { grid query(type:photo taken:2026-03-12..18 near:"Lisbon") {
        thumb $; on tap: open $ } }
  }
  card "Expenses" {
    table bind(@expenses-lisbon) editable columns[date, item, amount:money(EUR)]
    footer { sum amount; button "Find missing receipts" -> ask("match receipts to rows") }
  }
}
```

- **Surfaces stream in as Claude writes them.** With eager tool-input streaming, the tree renders progressively while it is generated. It becomes interactive only after full local schema validation, because eager streaming skips server-side validation.
- **Surfaces are data, not code.** They can't run arbitrary logic, draw outside their region, or touch the Seal. Logic lives in Weft skills, with explicit capabilities.
- **Every node is semantic.** Each has a role, label and value, so the accessibility tree comes for free. Claude answers "what am I looking at?" or "fill this form with my address" from structure, so computer use is never needed on Atrium's own UI.
- Pinned Surfaces are Vault objects, so they are versioned, editable by conversation and revertible.

### 5.8 Conductor: the Claude runtime
The Conductor has its own HTTPS/SSE client for the Messages API. Rust has no official SDK, and Atrium writes everything itself anyway.

**Request layout, built for the prompt cache:**
1. `tools`: stable and sorted.
2. `system`: the Atrium constitution, the Surface Markup and Weft specs, and the person's profile, kept frozen so it stays cached.
3. `messages`: the workstream history.

State changes such as screen contents, selection and time are appended as **mid-conversation system messages** rather than edited into the prefix. That is also the channel for operator instructions that resists prompt injection.

**Tool surface, the OS's interface for Claude.** All tools use `strict: true` except the streaming `surface.*` tools. `tool_choice` is `auto`, because Opus 5.5 doesn't support forced tool choice.

| Namespace | Tools |
|---|---|
| `vault.*` | `query`, `read`, `write`, `relate`, `history`, `revert` |
| `surface.*` | `show`, `update`, `close`, `pin` |
| `skill.*` / `task.*` | Write, compile and run Weft skills; spawn, schedule, budget and cancel tasks |
| `system.*` | Display, audio, power, network, input, policy |
| `io.*` | Import/export (USB media, connectors) |
| `seal.request` | Ask for consent with a structured description of the effect |

**How Atrium uses Claude API features**

| Claude API feature | Used for |
|---|---|
| Opus 5.5 (`claude-opus-5-5`), adaptive thinking, effort | The shell's model. Effort is chosen per turn: low for quick replies, medium by default, high for building skills and surfaces. Per-message effort (beta) keeps the cache intact |
| Fast mode (`speed: "fast"`) | Optional faster generation for interactive turns, at 2× the price |
| Fable 5.2 | Opt-in "deep work" mode for long, hard tasks |
| Haiku 5.5 + Batches | Bulk enrichment of imports; notification triage |
| Prompt caching, message threads (beta) | Low time-to-first-token on long workstreams. Threads send only new messages; if a thread can't continue, a new one starts from our own summary |
| Compaction / context editing | Very long workstreams; clearing stale tool results |
| Tool search (`defer_loading`) | Keeps the long tail of device and connector tools out of the prompt until needed |
| Web search / web fetch (server tools) | **The web arrives through Claude**, shown as native reader Surfaces with citations |
| MCP connector | Gmail, Calendar, GitHub, Slack and similar act as "apps" through remote MCP servers |
| Files API, PDF/image input | Large documents are uploaded once and referenced across turns |
| Memory tool (`memory_20250818`) | Backed by Vault memory objects. "What do you remember about me?" opens an editable Surface |
| Task budgets (beta), `display: "updates"` | Background Tasks pace themselves, and their progress notes appear in the Seal strip |
| Code execution (server) | Opt-in heavy data analysis. Data leaves the device, so it requires the Seal for private objects |
| Server-side fallbacks, `refusal` stop reason | Refusals are shown plainly, with an automatic fallback model |
| `inference_geo` | Data-residency setting |
| Managed Agents (optional) | Tasks that keep running while the machine sleeps. Opt-in, because data moves to the cloud |

**Cost:** an Opus 5.5 turn with a cached prefix of about 20k tokens costs roughly 2–4¢, so a heavy day of use costs a few dollars. A visible budget governor shows spend per workstream and per Task.

### 5.9 Weft: code Claude writes on the device
- **Why it exists:** Claude needs real logic that runs locally, quickly, offline and safely: batch photo operations, parsers, calculators, data transforms and Surface event handlers. rustc and LLVM can't ship because they are open source, so Atrium has its own small language and compiler.
- **Designed for an LLM author:**
  - a small, regular grammar
  - static types with local inference and no undefined behavior
  - **capabilities as explicit typed parameters**, e.g. `fn tidy(photos: Read<[Photo]>, out: Write<Collection>)`
  - Vault types as native types
  - structured concurrency
  - deterministic by default, so runs can be replayed
  - metered fuel and memory
- The whole spec fits in about 10k tokens and lives in the cached system prompt. Compiler errors are structured for Claude's fix loop.
- **The compiler is ours.** It goes parse → typed IR → SSA, then splits into two tiers. The baseline tier is a single-pass x86-64 backend that compiles in milliseconds. The optimizing tier adds register allocation, inlining, and AVX2/AVX-512 vectorization for hot loops.
- Each skill runs in its own Keel address space, holding only the capabilities it was granted. The type system is a second fence, not the only one.

### 5.10 Security and privacy
| Threat | Defense |
|---|---|
| Bugs in AI-written code | Rust; a microkernel; IOMMU-fenced, restartable drivers; least-privilege capabilities; fuzzing; model checking |
| Prompt injection (web pages, emails or documents telling Claude to act) | **Taint tracking.** Every context item carries its provenance. Any effectful call in a turn that read external content goes to the Seal, labeled "proposed after reading <source>" |
| Claude acting beyond intent | **Effect classes.** Reads are free. Local writes are journaled and undoable. Irreversible or external actions (send, pay, permanent delete, private-data egress, adding a connector) need the Seal and a physical key chord |
| Data exposure to the cloud | Sensitivity labels: local-only data never leaves, and Claude sees only a stub card. Cards go out before contents. The **Ledger** answers "show me everything you sent today". A max-privacy profile turns off features that aren't eligible for zero data retention, such as message threads |
| Spoofed UI and secrets | Only the compositor draws the Seal, on its own hardware plane. Passwords are typed into the Seal and never enter Claude's context. Claude has no tool that synthesizes input |
| Boot and physical attacks | Signed A/B images, TPM measured boot, PCR-sealed disk keys, an anti-rollback counter |

## 6. Languages ("the fastest possible")
| Layer | Language | Why |
|---|---|---|
| Ignition, Keel, drivers, Vault, network, Glass, Conductor | **Rust** (`no_std`, zero third-party crates) | Speed on par with C and no garbage collector. **The borrow checker reviews AI-written code without tiring** and rejects whole classes of bugs at compile time. `unsafe` stays in audited modules, targeting under 3% of lines |
| Entry stubs, context switch, syscall/interrupt paths, SMP trampoline | x86-64 assembly | These can't be written any other way |
| Hot kernels: memcpy, crypto, BLAKE3, UTF-8/JSON scanning, raster spans, IDCT, DEFLATE | x86-64 assembly (AVX2/AVX-512, runtime dispatch) | Wins the last 2–5× |
| GPU | Hand-written Intel Xe ISA, later AMD RDNA | A fixed set of about twelve kernels, so no compiler is needed |
| Generated logic | **Weft**, compiled to native x86-64 | Claude-authored, sandboxed, compiled on the device |
| Generated UI | Surface Markup (data) | Can't escape its sandbox |

The language matters less than doing less. Atrium has no POSIX layer and no legacy. It uses zero-copy rings, one NVMe queue per core, damage-tracked rendering, and polling on latency-critical paths. Performance is gated like correctness: boot-time, frame-time and throughput benchmarks run on every commit.

## 7. How I read "no open-source code"
- **The shipped image contains only code written for Atrium.** No crates, no vendored libraries, no ports. CI fails if `Cargo.lock` lists anything outside the workspace.
- **Build tools count as tools, not ingredients.** rustc/LLVM, QEMU and OVMF (test firmware) never ship. One gray area: Rust's `core`/`alloc` libraries are compiled into the binary. I treat them as part of the language. The purist alternative is `#![no_core]` with our own core library, which costs time but can be done later.
- **Specs are fair game:** UEFI, ACPI, the Intel SDM, PCIe, NVMe, xHCI, USB, virtio, RFCs, OpenType, Unicode, PNG/JPEG and the Intel GPU PRMs.
- **Data isn't code, but it needs your decision:**
  - fonts: commission or license a typeface; M0 uses an original bitmap font that Claude draws
  - Unicode tables, CA roots, tzdata, keyboard layouts
  - **vendor firmware blobs** (GPU GuC/HuC on newer Intel, Wi-Fi, CPU microcode): proprietary, not open source. Tier-1 hardware is picked to need as few of them as possible.
- **The clean-room claim has limits, stated plainly.** Agents work only from specs, never with open-source implementations in their context, and the output is scanned for similarity against major codebases. Still, the model was trained on public code, so "clean room" describes the process, not a guarantee of provenance.

## 8. How an AI builds ~650k lines coherently
- **Interfaces first.** Our own IDL defines every service boundary, and bindings are generated from it. An architect agent owns the IDL and the invariants, component agents implement, reviewer agents audit, and adversarial agents fuzz and attack.
- **Spec → tests → code.** Each component starts as executable tests derived from its spec: RFC vectors, NIST CAVP, the RFC 8448 TLS traces and golden images.
- **Verification stack:**
  - the type system, plus unit and property tests
  - coverage-guided fuzzing
  - differential tests against reference tools on the dev host (these never ship)
  - model checking for Keel and the Vault journal
  - **power-cut injection:** kill QEMU at random points and check that the Vault recovers
  - timing tests for the crypto
  - human security audits of the crypto, TLS, Keel and the Seal before any real data is stored
- **CI:** every commit boots a QEMU matrix and runs scripted UX scenarios over QMP (type, screenshot, assert). Nightly runs use reference hardware. Claude also drives Atrium end to end through its own tool surface, e.g. "import 1,000 photos, find the beach ones, undo".

## 9. Size and performance budget
| Component | Est. lines |
|---|---|
| Ignition | 5k |
| Keel | 25k |
| Platform (ACPI/AML, PCIe, IOMMU, power) | 40k |
| Drivers (virtio, NVMe, USB stack, NIC, HDA, TPM) | 60k |
| Intel Xe display and GPU | 80k |
| Network, TLS, crypto, HTTP/2, JSON | 60k |
| Vault, including FAT/exFAT codecs | 60k |
| Glass (compositor, raster, text, codecs) | 110k |
| Surfaces runtime and widgets | 80k |
| Conductor, Weft, shell/Reflex/Seal | 130k |
| **Total** | **~650k** |

Tests and tooling add about as much again. Wi-Fi, Bluetooth, AMD and video add another 150–250k later.

| Metric | Target |
|---|---|
| Handoff → first frame | < 150 ms |
| Handoff → Atrium usable | < 1 s |
| Keypress → pixel | < 10 ms at 120 Hz |
| Reflex intent | < 16 ms |
| `@`-search over 1M objects | < 20 ms |
| OS overhead per Claude call | < 3 ms |
| Driver crash → recovered | < 100 ms |
| Idle RAM | < 300 MB |
| System image | < 60 MB, excluding fonts |

## 10. Roadmap
| Milestone | Adds | Exit test |
|---|---|---|
| **M0 Spark** | Ignition, Keel core, virtio, framebuffer and bitmap font, TCP/IP, TLS 1.3, HTTP, SSE/JSON | In QEMU: boot, type, and Claude's answer streams onto the screen |
| **M1 Atrium** | Vault v1, the tool loop, Surfaces v1, CPU compositor, workstreams, Reflex, Seal v1, Ledger, vector fonts | "Import these 500 files, show last summer's receipts as a table, undo that" |
| **M2 Metal** | Reference mini-PC: NVMe, xHCI/HID, I225/I226, HDA, ACPI/AML, TPM boot, disk encryption, A/B updates, USB import/export | Usable as a daily machine on wired networking |
| **M3 Forge** | Weft, Tasks with budgets, MCP connectors, enrichment, PDF viewing, HTTP/2, more codecs | "Make me a habit tracker" yields a pinned app; a weekly receipts Task runs |
| **M4 Glass** | Native Intel Xe display and GPU, 120 Hz, HiDPI, multiple monitors; Wi-Fi and WPA3; laptop power management | Usable as a daily laptop |
| **M5 Reach** | AMD and RDNA, Bluetooth, voice (needs a speech-recognition path), video, CJK/Indic and IME, screen-reader voice | Broader hardware and accessibility |

## 11. Risks and the genuinely hard parts
1. **The web.** A real browser engine is a multi-year project of millions of lines, so Atrium ships none. Instead, Claude's web search and fetch feed native reader Surfaces, and services come through MCP connectors. JavaScript-heavy web apps (banking portals, Figma, Docs editing) still won't work. **This is the biggest product risk.**
2. **Cloud dependence and cost.** Offline, Reflex mode is the floor. Caching, per-turn effort and budgets keep cost down.
3. **Prompt injection against an agent with OS powers.** It can be contained (taint tracking, the Seal, reversibility) but not solved.
4. **From-scratch crypto and TLS.** This is the highest-stakes code. It needs test vectors, timing tests and an external audit before any real data.
5. **Hardware breadth.** ACPI quirks, s2idle power efficiency and Wi-Fi all hurt; the answer is a short certified hardware list.
6. **The scale of Intel's GPU stack**, plus GuC firmware on newer parts.
7. **Keeping ~650k AI-written lines coherent.** Mitigated by IDL discipline, an architect agent, and CI that boots every commit.
8. **Legal.** Codec patents (H.264/HEVC) and questions about the provenance of the clean-room code.

## 12. Decisions I made for you (all reversible)
| Decision | Choice | Main alternative |
|---|---|---|
| Platform | x86-64, UEFI only | Also support legacy BIOS |
| Languages | Rust, assembly and GPU ISA; Rust `core` allowed | Purist `no_core` |
| Kernel | Capability microkernel with user-space drivers | Monolithic (faster to write, less contained) |
| Where Claude runs | Cloud API, no local LLM. Claude weights aren't distributable, and a non-Claude local model would break "Claude-first" | None |
| Models | Opus 5.5 for the shell, Haiku 5.5 for background enrichment, Fable 5.2 opt-in | Opus everywhere, or Sonnet 5.5 for the shell to save cost |
| Web | No browser; the web comes through Claude and MCP | Build a no-JS HTML/CSS renderer later |
| Users | One user per device | Multiple users |
| First real hardware | Intel mini-PC, then a laptop | AMD first |
| Data assets and firmware | Allowed: fonts, Unicode data, CA roots, vendor blobs | Original fonts only, blob-free hardware only |

## 13. If approved: build M0 "Spark" here

**Goal:** prove the thesis end to end in its smallest form. A machine running only our code boots, takes typed input, talks to Claude over our own TLS, and streams the answer onto a screen we draw.

**Layout.** The code goes in a new `/home/user/atrium/`, with this report saved there as `DESIGN.md`.
```
atrium/
  ignition/   UEFI loader                  (target x86_64-unknown-uefi)
  keel/       kernel                       (target x86_64-unknown-none)
  lib/        crypto · tls · net · http · json · sse · font   (no_std, host-testable)
  servers/    virtio · netd · glass-fb · conductor-min        (user space)
  xtask/      dev tool: build ESP image, run QEMU, QMP scenarios (never ships)
```

**Checkpoints, each one demoable:**
1. **Boot.** Ignition loads Keel; for now both live on the ESP, and they move to raw A/B partitions in M2. Exit: serial prints `Keel up: N CPUs`, and the framebuffer shows the Atrium frame in our original bitmap font.
2. **Kernel core.** Paging, GDT/IDT, x2APIC timer, SMP, capabilities, threads, IPC and rings, user mode. Exit: typing through virtio-input edits the Prompt line.
3. **Network.** PCIe enumeration, virtio-net, ARP/IPv4/DHCP/DNS/TCP. Exit: a DHCP lease, `api.anthropic.com` resolved, and a TCP connection established.
4. **Crypto and TLS 1.3.** SHA-2, HMAC/HKDF, AES-GCM (AES-NI), ChaCha20-Poly1305, X25519, ECDSA and RSA-PSS verification, X.509 with root certificates, a DRBG seeded from RDSEED and virtio-rng, and RTC time. Exit: the RFC 8448 traces are reproduced in host tests, then a real handshake completes.
5. **Claude link.** HTTP/1.1 keep-alive, JSON, SSE, and the streaming Messages API on `claude-opus-5-5`. Exit: tokens render live in the Atrium frame.

**What I found in this container (checked with read-only commands):**
- **Already installed:** Rust 1.97 stable, clang/lld and nasm.
- **Missing but installable:** QEMU and OVMF, from reachable Ubuntu mirrors, for dev/test only. `static.rust-lang.org` is reachable for `rustup target add x86_64-unknown-uefi x86_64-unknown-none`.
- **No `/dev/kvm`:** QEMU will run in TCG mode, which is slower but fine for M0.
- **Network path to the API:** `api.anthropic.com` is reachable directly; it returns 401 without a key. The TLS session is re-terminated by this sandbox's egress gateway (TLS 1.3, X25519, an RSA-PSS certificate from a sandbox CA). For this environment, dev builds load that CA at test time through QEMU `fw_cfg`, and release builds ship only the public root store. It is also a useful early test of RSA-PSS and chain validation.
- **The live test needs an Anthropic API key.** I'll ask for it at checkpoint 5 through the environment's secure credential form, or pass it in via `fw_cfg`. It is never put in the image.

**Verification**
- `cargo test` on the host for every `lib/` crate:
  - RFC 7748 (X25519), RFC 8439 (ChaCha20-Poly1305), NIST GCM vectors
  - RFC 8448, the full TLS 1.3 handshake traces
  - TCP state-machine tests, JSON/SSE fuzzing, font golden images
- `cargo xtask run`: QEMU q35 with OVMF, 4 vCPUs, virtio-net/input/gpu, and serial on stdout. It asserts the boot-log lines for each checkpoint.
- `cargo xtask e2e`: a QMP script types "Say hello in five words". It asserts that the SSE `message_stop` event arrives and the text appears in a serial mirror of the frame, and saves a `screendump` PNG for a person to look at.
- `cargo xtask e2e --mock`: the same run against a host-side mock SSE server with a dev CA, so CI needs no key and spends no tokens.
- A provenance check that fails if any crate outside the workspace appears.

## 14. Lessons and reversals (updated at every checkpoint)

Each checkpoint answers two questions: *what did we learn that challenges this design*, and
*what would we do differently if starting today*. Reversals are recorded here, not silently
edited into the sections above, so the original reasoning stays visible.

### After M1.2 (Dec 2026)
**What we learned**
1. **The transcript UI appeared by default.** Nobody chose a chat app, but the easiest thing to
   build was a scrolling log, so that's what got built. Defaults from today's chatbots pull hard;
   the canvas needs to be designed on purpose (docs/redteam.md ★2).
2. **The Vault became files in disguise.** One blob plus string properties per imported file is
   BFS/WinFS again. Nothing distinguishes the receipt's own text from a guess or a correction
   (★1). Reversal: sources + claims, event-sourced, with projections (redteam.md §2).
3. **Authority sits with processes, not intents.** The conductor holds every capability for
   the whole session, so a Seal bolted on later would be decoration (★3). Reversal: a broker
   and intent-scoped delegations land *before* any write tool (alternatives.md §3).
4. **Plumbing was the bulk of the work, and it was tractable.** TLS, TCP, FAT and the Vault log
   took most of the lines, and all of them converged quickly because each had an oracle (RFC
   vectors, mkfs.fat, power-cut injection). The novel parts have no oracle yet, so they're at
   risk of being judged by demos. Reversal: the benchmark comes before M1.3 (docs/m1.md).
5. **Mock-driven development has a ceiling.** The mock Messages API proves the plumbing, but
   it's scripted: it can't tell us whether Claude writes good queries, picks the right objects
   or wastes tokens. Every bet in the kill-criteria table needs the real model.
6. **The synthetic corpus is too clean.** Every receipt has `Merchant:`/`Date:`/`Total:` lines,
   so heuristics score perfectly and enrichment can't show its value. A benchmark corpus needs
   mess (scans, inconsistent formats, duplicates) and ground truth.
7. **Undo by cause has a sharp edge.** Revert skips objects someone changed later, so conflicts
   are real; external effects (email, payment) can't be undone at all. Undo is a strong local
   guarantee, not a universal one, and the UI must say which is which.
8. **Hand-written TLV protocols are cheap per message and expensive per feature.** Every service
   added a protocol module on both sides. The broker's typed effects should come from an IDL.

**What I'd do differently starting today**
- Build the host simulator and the benchmark in week one, and connect the real model as early
  as possible: ideas get judged in seconds, against a baseline, not in a QEMU demo.
- Start the Vault as a claims log from day one. The log engine is the same; only the payload
  differs, and migrating later is harder than starting right.
- Draw a state-first canvas from M0, with the conversation as a short-lived control channel.
- Put the broker in before the first tool, so no code path ever gives the model raw authority.
- Spend less on plumbing breadth (HTTP keep-alive tuning, FAT long-name edge cases) until the
  novel parts have been measured.

### After checkpoint 2.5: measurement (Dec 2026)
**What we learned**
1. **Under honest conditions, Atrium was behind.** On a messy corpus, with a
   *perfect* model writing the programs, the shipped import gets 20 of 40 tasks
   right against 26 for a modelled folder-and-apps user. It scores 0 of 8 on
   sums. The tidy corpus had hidden this completely. Speed and effort were never
   the problem (about 1 step and 16 s per task against 28 steps and 40 s); being
   right was.
2. **Meaning at import is the bet's load-bearing wall.** Better local
   heuristics reach 25 and ideal enrichment reaches 35. Almost all of the gap is
   in what import understands, not in how Claude asks. "No filesystem" stands
   or falls with enrichment quality, which is still unmeasured (no key).
3. **"Results go to the screen, not through the model" works, and has a cost.**
   Claude received 41× less data than a conventional function-call API would
   have sent it. But tasks that need per-item judgement ("title each untitled
   note by its content") become inexpressible: the model never sees all items,
   and a changeset can't carry a different value per object. A deliberate
   per-item path is needed (map over items, or the model reads in pages).
4. **Totals are all-or-nothing.** One unread receipt photo makes a sum wrong.
   Any view that aggregates must say what it couldn't count, and it now does.
5. **The simulator paid for itself immediately.** It found an undo bug (a
   cancelled-out later change counted as a conflict) and two UTF-8 crashes in
   import, and QEMU agreed with it on 39 of 39 results. Ideas now take seconds
   to test.
6. **Undo by cause is exact and cheap.** It restored the exact prior state in
   6 of 6 change tasks and kept a later change when an earlier one was undone.
   Whether it makes people delegate more is still an open question that only
   people can answer.

**Reversals**
- **Default order.** Unsorted results are now "most recent first". It was
  insertion order, which differed between machines and made "open my note about
  X" arbitrary.
- **The conversation stops being the desktop.** The canvas shows views, and
  the conversation keeps only the last exchange. This was decided in the
  red-team and is now implemented in glass and the conductor.
- **Revert compares states**, not who wrote last.
- **The plan.** v2 heuristics ship next. Enrichment becomes claims. The claims
  spike moves ahead of lenses.

**What I'd do differently starting today:** build the messy corpus and its
answer key first, before any of the Vault, so that every component is born
with a number attached.

### After M1.3: the broker (Dec 2026)
**What we learned**
1. **"Atomic" was not true before this checkpoint.**
   - What happened: the Vault flushed but had no commit records, so a power cut
     could keep half of a batch. The undo spike's claim of exactness held only
     while the power stayed on.
   - Fix: commit records plus chained records. The new crash tests found that a
     commit counts as soon as its 48-byte header reaches the disk, which is
     correct but worth knowing.
2. **Putting the broker in a separate process cost little, because the logic
   was already sans-IO.** The warden is about 300 lines of wiring around
   `lib/shell`. vaultd runs the same `vaultstore` code as the simulator, so
   QEMU still matches it on every line (39/39). Sans-IO cores are the cheapest
   way to move a trust boundary.
3. **Channel identity made a good security primitive.** Only the broker's
   channel can draw the Seal, and only the broker receives the chord. No new
   kernel feature was needed, just careful wiring in init. The weak spot is the
   turn boundary: the conductor tells the broker when a new request starts, so
   it can clear taint. A trusted turn boundary needs the Prompt itself behind
   the broker, or kernel labels (M2).
4. **Journal records must not share a cause with the change they describe**,
   or undoing the change deletes its own record. They now live under their own
   cause and are written in the same commit as the change.

**Reversals**
- **The Ledger is gone as a separate idea.** The effects journal in the Vault
  is the Ledger, the undo timeline and the audit log.
- **v2 import ships.** Import takes two passes for duplicate detection: 517 ms
  instead of 268 ms for 500 files.
- **The conversation log is not mediated.** It is the conductor's own record,
  but it can only ever add `message` objects.

### After M1.4: lenses (Dec 2026)
**What we learned**
1. **Lenses fell out of the data model almost for free.** A lens is just an
   object holding a program. Mediation, undo, the journal and "Claude can
   edit it" all came from what already existed. "Pin" and "unpin" are a
   property change. This is the strongest evidence so far that "views over
   shared data" beats "apps".
2. **A saved view is only as right as the import underneath it.** Reopening
   "Summer receipts" is instant and live, but on v1/v2 import it is live *and
   wrong* (it misses e-mailed and photographed receipts), exactly like the
   folder baseline's saved spreadsheet. Lenses solve stability, not correctness.
3. **The per-item path weakened the context economy.** `| read` made W06
   possible, and the summary-only ratio went from 41× to 23×. That's the right
   trade, as long as `read` stays explicit and capped.
4. **Editing is plumbing that the novel parts need.** An in-place editor took
   a sans-IO buffer, a focus switch and a caret. It ran correctly in QEMU the
   first time because the same code had been tested on the host first.
5. **A small parser bug was caught late.** The tool layer used the
   single-statement parser to decide read versus write, so every
   multi-statement change was refused. The benchmark caught it; unit tests
   hadn't covered the tool path for `;`.

**Reversals**
- **Apps are dropped** in favour of lenses with the text editor as the system
  lens (alternatives.md §2), now built.
- **"Damage-tracked compositor" stays dropped.** Full redraws were fine for
  every scenario here.

### After M1.5: the Seal (Dec 2026)
**What we learned**
1. **The diff is the consent.** A summary line ("delete 15 receipts") asks for
   trust; a list of the 15 receipts by name lets the person check. Computing it
   cost nothing: a proposal is diffed against current rows, and a past entry
   against the Vault's own version history.
2. **Redo had a silent bug before this checkpoint.** Undoing an undo restored
   the data but left the original entry marked "undone", so the timeline lied.
   Fixed in the store, and therefore persistent, with a reboot test.
3. **One prompt in 46 tasks** is far below the habituation threshold, but only
   because M1 has no external effects. The number will rise with e-mail and
   payments. It is the one to watch.

**Reversals**
- **The timeline is navigated by keyboard ("history"), not by clicking the
  strip.** There is no pointer yet, and the keyboard path made it testable in
  QEMU.

### After M1.6: workstreams and Reflex — and M1 as a whole (Dec 2026)
**What we learned**
1. **A workstream is mostly a filter, not a container.**
   - It has its own canvas and conversation, and its own slice of the shared
     journal (by intent).
   - Its lenses are tagged with it, and its policy sits on one object.
   - No data moved anywhere, which is the "goals, not containers" claim from
     the red-team, now built.
2. **Authority has to be the person's, even against the person's own text.**
   Typed words reach the broker through the conductor, so they are "reflex",
   not "person". Widening a workstream's policy therefore takes the chord. It
   felt like friction while building, and it's correct.
3. **Learning needs a boundary.** Reflex can only learn a phrasing once the
   turn is over (Claude may still be calling tools). The broker sees turn
   boundaries, so learning moved there from the conductor. Templates are a
   real but small win: they are exact apart from one-word slots.
4. **Simulator parity paid off again.** Four more features crossed the process
   boundary with 85/85 identical results. Every mismatch during development
   was a real ordering difference, such as a turn boundary the simulator
   hadn't mirrored.

**M1 in one paragraph.**
- **What M1 built:** a working broker-mediated shell. Views bound to queries,
  lenses, changesets with the exact diff in the Seal, undo and redo by cause
  that survive power cuts and reboots, workstreams with policies, and a Reflex
  that learns. All of it runs identically on Linux and in QEMU.
- **Where Atrium stands against folders:** 34 of 51 tasks right with the
  shipped import against 33, at a fraction of the steps; 47 with ideal
  enrichment.
- **The two things that decide the bets, both unmeasured:** whether Claude
  writes these programs as well as the oracle, and whether model enrichment
  gets close to the ideal. Both need an API key. They come before anything in M2.

**What I'd do differently starting today:** run the real model from the first
week, even on a budget. Every number here is an upper bound on Claude's part.

### After M2.1: export, the first irreversible effect (Dec 2026)
**What we learned**
1. **The outbox pattern separates deciding from doing.** The shell decides
   (mediation, the Seal, the journal), and the broker performs the effect and
   reports back. The same split will serve e-mail and payments: only the
   performer changes.
2. **Irreversible effects need the Seal more than undoable ones do.** Exports
   always ask, even for the person's own typed programs, and list every file.
   This doubled Seal prompts in the benchmark, to 3 in 51 tasks, which is
   still far below the habituation threshold.
3. **Mocks drift from the protocol, too.** The mock routed `export` to the
   read tool because its keyword list predated export. The broker refused
   correctly, and the harness then waited on a chord with nothing pending.
   Harness inputs should fail fast when the expected state isn't there.
4. **Writing FAT against three independent oracles** (mkfs.fat, fsck.fat,
   mtools) caught nothing. That was the point: the oracle-first habit from M0
   made plumbing boring.

### After M2.2: the encrypted Vault (Dec 2026)
**What we learned**
1. **The trusted input path generalised cheaply.** The chord channel from
   M1.3 became a "secure mode": while the broker asks for a passphrase, every
   key goes to it. That took one flag in inputd. Owning the screen (the Seal)
   and the keys (secure mode) in one process is what makes "Claude never sees
   your passphrase" a structural claim rather than a promise.
2. **Encryption meant rethinking nonces.** The log can roll back after a crash
   and reuse sequence numbers, so a nonce built from them would repeat under
   the same key, which breaks GCM. A per-session random prefix plus a counter
   avoids that. The power-cut tests now run on encrypted vaults too.
3. **The vault test oracle extends to a "nothing in plaintext on disk"
   check**, in unit tests and on the real QEMU disk image. A cheap test that
   would have caught a leaky format immediately.

### After M2.3: the Vault on NVMe (Dec 2026)
**What we learned**
1. **A narrow storage interface made the swap almost free.** The Vault only
   needs `sectors`, `read`, `write` and `flush`, so moving it to NVMe was a
   250-line driver and a two-way enum in vaultd. The Vault format, the
   encryption and every test above it were untouched. This is the payoff of
   "no filesystem": there's no block layer to port.
2. **The driver worked on its first boot against QEMU's NVMe model.** Writing
   from the specification and testing against an independent implementation
   (the same habit as FAT and TLS) keeps plumbing boring. The real risk is
   physical controllers, which the model can't stand in for.
3. **Crash tests belong in the system harness, not only in unit tests.** The
   Vault's unit tests already cut power mid-flush on a simulated disk.
   `cargo xtask powercut` now kills QEMU at spread-out points of a real
   import and checks that the Vault reopens, keeps a whole prefix of the
   import, and takes new writes. It found no storage bug. It did expose a
   product gap: an interrupted import starts again and duplicates what it had
   already stored.
4. **Aim fault injection at events, not at the clock.** The first version cut
   at fixed times after typing "import". Two of six cuts came before
   anything was written and two after the import had finished, so only two
   tested anything. Starting the clock when the first batch is stored put six
   of eight cuts mid-import. The same will apply to cutting power during an
   export or an unlock.

### After M2.4: USB (Dec 2026)
**What we learned**
1. **The largest driver also worked on its first boot.** That was the
   payoff of splitting it: everything that doesn't touch hardware (TRBs,
   contexts, rings, descriptors, BOT, HID) went into `lib/usb` with host
   tests first. The driver was then mostly sequencing. Two "failures" on the
   way were in our own test scripts (log lines expected in the wrong order),
   not in the driver. The caveat from M2.3 stands: QEMU's models are lenient,
   and physical hardware is still the real test.
2. **Routing every keyboard through one process kept the trust model
   intact.** USB keys go to inputd exactly like virtio keys. So the consent
   chord and the passphrase's secure mode needed no change, and the whole
   benchmark, chords included, ran on a USB keyboard.
3. **USB broke an assumption we hadn't written down.** "A physical chord"
   assumed the keyboard belongs to the person. Over USB, anything can say it
   is a keyboard. Keyboards that appear after startup are now a lower trust
   class: they can type but not approve. That's recorded in the red-team
   doc as a first step, not a fix. New hardware classes deserve a pass over
   the trust model, not just a driver.
4. **Hot-plug changed the shape of mediad, not only usbd.** "A disk present
   at boot" became "media that come and go". The conductor learned to say a
   drive was removed, and an export with no stick fails plainly. Testing it
   needed QEMU block nodes that outlive an unplugged device. Without
   re-plugging, the harness would never have exercised that path.

### After M2.5: a real network card (Dec 2026)
**What we learned**
1. **The one bug was the kind a spec states but a simulator might skip.**
   After a reset, the copper PHY needs autonegotiation restarted. QEMU's
   82576 model insists on it, as hardware does, which made it a good
   oracle. Before this checkpoint, the risk with emulators had been
   leniency.
2. **A narrow interface under the stack paid off again, as with the Vault's
   four disk functions.** TCP/IP didn't change for a new card; netd gained
   one enum.
3. **Atrium no longer needs virtio on its main path.** The benchmark ran on
   the device classes the reference mini-PC has: NVMe, xHCI, an Intel
   Ethernet card. What's left between this and the real machine is
   physical: firmware quirks, PHY timing, and the I225's own PHY access.

### After M2.6, part 1: ACPI power (Dec 2026)
**What we learned**
1. **AML is the first code Atrium runs that it didn't write.** The
   interpreter runs firmware's own methods. QEMU's CPU-hotplug handler was
   the best test we had, because it is real firmware logic and it reached
   the Notify its authors intended. Host tests with iasl-compiled ASL
   covered the cases QEMU can't produce (an embedded controller, a lid).
2. **A kernel thread found a scheduler rule we had only ever obeyed
   implicitly.** `block()` and `schedule()` need interrupts off. Syscalls
   enter that way, but our first kernel thread didn't. It was silently
   "reaped" after its first sleep, with no panic and no trace. The fix was
   three lines. The lesson: kernel-thread code needs the same preconditions
   that syscall paths get for free, and they should be asserted, not
   assumed.
3. **Holding a channel works as a permission.** Rather than a new syscall,
   the right to switch off is the channel to the ACPI thread, given only to
   the broker. It's the same pattern as the Vault channel and the chord.
4. **Saving on shutdown wasn't needed, because the Vault was designed
   never to need it.** Every change commits as it happens, so the power
   button only has to say so. The power-cut test from M2.3 is what makes
   that claim checkable.

### After M2.6, part 2: A/B images (Dec 2026)
**What we learned**
1. **The whole policy is one pure function, which made it testable before
   any firmware ran.** Choosing a slot, taking a try, marking bad or good:
   `Bcb::choose` and friends are tested on the host. Ignition, vaultd and
   the harness only move sectors around them. The QEMU test (15 boots,
   seven scenarios) then passed on its first run on both disk types.
2. **Write the decision before acting on it.** Ignition records the try
   before it boots the slot, so a hang or a crash costs that slot a try
   without anyone noticing anything. This is the same idea as the Vault
   committing before it replies.
3. **Updates are an external effect like export, and needed the same
   path.** A verified image is a proposal, the Seal names the version, the
   chord approves, and only then is anything written. The trust model from
   M1.3 needed no new idea for this: just one more kind of effect.
4. **We changed the design where the original plan was harder to test.**
   §5.1 put the boot counters in a UEFI variable. A raw sector serves the
   same purpose, can be set up by the test harness, and needs no firmware
   runtime calls from Keel. It's recorded as a reversal, with its cost:
   firmware tools can't see it.

### After M2.6, part 3: the TPM — and M2 as a whole (Dec 2026)
**What we learned**
1. **Seal to the boot loader, not the kernel, when the boot loader checks
   the kernel.** Sealing to PCR 9 (the image) would need a re-seal on every
   update. Sealing to PCR 4 (Ignition) instead keeps the chain: the TPM
   vouches for Ignition, Ignition vouches for the signed image, and A/B
   updates need nothing from the TPM.
2. **Let the TPM count the guesses.** We made the passphrase the sealed
   object's authorization value instead of only mixing it into a key, so
   the TPM's dictionary-attack protection applies. A stolen disk gives an
   attacker nothing to brute-force offline.
3. **A security mechanism found the bug.** The lockout after a few test
   reboots was the TPM working as designed: a reset without an orderly
   shutdown counts as a guess. The fix (TPM2_Shutdown as soon as the Vault
   is open) also documents when Atrium is done with the TPM.
4. **Host oracles first, again.** `tpmcheck` against swtpm over TCP
   matched the policy digest to the spec's formula before any QEMU run.
   The QEMU test then failed only on the lockout above.
5. **M2's pattern:**
   - Every driver and protocol had an independent implementation to test
     against: QEMU's devices, mtools and fsck, iasl, swtpm, the RFC 8032
     vectors.
   - Every part that doesn't touch hardware had host tests first: lib/usb,
     lib/aml, lib/sysimage, lib/tpm and the descriptor formats.
   - Six of the checkpoints worked on their first boot. The fixes that were
     needed were all things the spec states but a reader skips: PHY
     autonegotiation, interrupts off in the scheduler, the TPM's orderly
     shutdown.
   - What none of that replaces is real hardware.

### After the M2 follow-ups: laptop keyboards and hubs (Dec 2026)
**What we learned**
1. **Even I/O ports can be capabilities.** x86 port I/O looks global, but
   one handle per port range, checked by Keel on each access, gives inputd
   the PS/2 controller's two ports and nothing else. That is the same rule
   as memory-mapped devices, kept for the oldest interface on the machine.
2. **A byte can mean two things.** In Scan Code Set 1, left Shift's release
   and the keyboard's "self-test passed" are both 0xAA. The host tests
   passed because they never released Shift. The first typed sentence in
   QEMU showed it. The decoder now reads 0xAA by context, and the test that
   catches it is in `lib/ps2`.
3. **Hubs were a data problem more than a driver problem.** Once a device's
   place was a value (root port, route string, translator), enumeration
   behind a hub was the root-port path with a different reset. Recursive
   detach was a few lines. The hub code worked on its first boot in QEMU.
4. **Know what the emulator can't show.** QEMU's hub is full-speed, so the
   high-speed and USB 3 hub paths are host-tested only. The docs say so,
   instead of counting two passing QEMU runs as coverage of all three.
