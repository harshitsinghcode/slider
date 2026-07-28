# Slider

**An agent-native operating system.**

Traditional OSes schedule *processes*. Slider schedules *agents*.

Status: design locked, implementation not started.
Last updated: 2026-07-23

---

## 1. The problem

Today you run an AI agent as a normal program on Linux, macOS or Windows.

That agent runs with **your entire user account's permissions**. It can read
`~/.ssh`. It can `rm -rf`. It can burn your API credits while you sleep. The
operating system has no idea an agent is running at all — it just sees
`python3`.

Every guardrail we have today (sandboxes, allowlists, confirmation prompts)
lives *above* the kernel, in the same trust domain as the agent. That is the
wrong place. Untrusted, LLM-generated behaviour needs enforcement *below* it,
not beside it.

## 2. The thesis

Make the **agent** a first-class kernel primitive, the way the **process** is
in Unix.

An agent is a scheduling unit that owns:

- a **goal** (what it is trying to do)
- a **capability set** (what it is allowed to touch)
- a **budget** (CPU time, memory, and inference tokens)
- **persistent state** (survives reboot)

Four properties fall out of this, and none of them are retrofittable onto Linux:

| Property | What it means |
|---|---|
| **No ambient authority** | An agent can only touch what it holds a capability for. Everything else does not exist for it — not "denied", *absent*. |
| **Real kill switch** | Killing an agent is the scheduler refusing to run it. The agent cannot block, catch, or ignore it. |
| **Tokens are a kernel resource** | Metered like CPU and RAM. A runaway agent cannot spend unbounded money. |
| **Agents outlive reboots** | Agents are kernel objects, not processes. Freeze mid-execution, resume tomorrow. |

## 3. Non-goals

Being explicit about this, because it protects the project from becoming a
worse Linux:

- **Not a desktop OS.** No web browser, no games, no office suite, no media.
- **Not a daily driver.** It will not replace anyone's laptop.
- **Not broad hardware support.** VMs first. Real hardware is a stretch goal.
- **Not a window manager.** The UI is one screen. See §6.
- **Not running models locally.** Inference is a syscall to somewhere else.

Slider is closer to a **control room** than a desktop. Docker is not anyone's
desktop either, and that is fine.

## 4. Who it is for

The developer who is *already* running agents and is nervous about it.

Not general consumers. Not children. The realistic deployment is a spare
laptop in the corner running agents overnight, a VM window on a dev machine,
or a small always-on box.

## 5. Architecture

Microkernel discipline: only what is required for **trust** goes in the
kernel. Everything else is userspace and can crash without taking the system
down.

```
  ┌────────────────────────────────────────────────┐
  │ USERSPACE (ring 3)                             │
  │                                                │
  │   slider-shell    the board UI (§6)            │
  │   slider-agentd   spawns + supervises agents   │
  │   slider-infer    talks to the model backend   │
  │   <user agents>   capability-limited, ring 3   │
  └────────────────────────────────────────────────┘
                        ↕  intent bus
  ┌────────────────────────────────────────────────┐
  │ KERNEL (~5-6k lines, target)                   │
  │                                                │
  │   capability table    who holds what           │
  │   scheduler           + budget + kill switch   │
  │   intent bus          IPC routing              │
  │   infer()             inference syscall        │
  │   memory              paging, heap, quotas     │
  │   framebuffer         hands out a memory region│
  └────────────────────────────────────────────────┘
                        ↕  virtio-serial (JSON)
  ┌────────────────────────────────────────────────┐
  │ HOST BRIDGE (Python, outside Slider)           │
  │   inference · network · headless browser       │
  └────────────────────────────────────────────────┘
```

`slider-shell` is an ordinary userspace process holding only
`ui.framebuffer` and `agent.observe`. If it crashes, agents keep running and
the kernel restarts it. Contrast: when `explorer.exe` dies, the desktop dies.

### 5.1 The bridge-first strategy

**This is the single most important engineering decision in the project.**

Every external capability ships in two phases:

1. **Bridge phase** — the kernel has no driver. Requests go over one
   virtio-serial pipe to a host process that does the real work.
2. **Native phase** — a real in-kernel driver replaces the bridge.

The syscall ABI is identical in both phases, so **userspace never changes**.

This buys a demoable product in ~2 months instead of ~2 years. Gmail works in
week 9 without a TCP stack existing.

It is also not a cheat: the bridge is a natural **enforcement checkpoint**.
Capabilities get checked there, in a place the agent cannot reach.

## 6. The UI

One screen. Not a desktop, not a window manager, not an app launcher.

```
SLIDER                                    today: ₹340 left

  RUNNING
  ▸ mail-triage      sorting inbox           2m14s   1.2k tok  [mail.read]
  ▸ csv-report       140/200 files           0m31s   0.4k tok  [fs.read:/data]

  SLEEPING
  ▹ backup-watch     wakes 02:00             slept 6h ago

  >_ _
```

This is not a task manager hidden in a menu. **This is the entire interface.**
"Screen" in Slider means: who is working, what they are doing, what it costs.

Rendering: linear framebuffer from the bootloader, an embedded bitmap font,
double-buffered. Text-grid layout, but deliberately styled — own font, own
palette, own spacing.

**No mouse.** Keyboard-driven. Adding a mouse produces a half-built window
manager, which makes Slider *weaker*.

Input: PS/2 keyboard (port `0x60`) — works perfectly in VMs. USB HID needs an
xHCI driver, which is 2-3 weeks on its own, so real hardware waits.

## 7. Resources

The four classic OS resources. Every OS has them. Slider is not novel for
having them — it is novel for how they are **allotted, metered, and revoked**.

### Compute — week 2, kernel
Preemptive scheduler. The twist: a normal scheduler asks *"who needs CPU?"*.
Slider's asks *"who still has budget?"*. Budget exhausted → no CPU. That is
the kill switch.

### Memory — week 1, kernel
Paging, frame allocator, heap. Per-agent address spaces, isolated by hardware
page tables rather than software checks. Per-agent RAM quota. Agent memory is
**snapshottable** — this is what makes freeze/resume possible.

> **Naming collision, worth being careful about:**
> **RAM** = a running program's working data, kernel, week 1.
> **Agent memory** = what an agent *remembers* across runs. That is a
> database in userspace, built on top of files. Different thing entirely.

### Storage — bridge week 4, native ~week 12
Phase 1: RAM disk + host bridge; files live on the host.
Phase 2: `virtio-blk` driver + a real filesystem. **FAT32 first** — boring,
works, and Windows can read the image. Slider's innovation is not in
filesystems.

The twist: there is no global `/`. An agent granted `/data` sees `/data` as
the whole disk. Nothing else exists for it.

### Network — bridge week 9, native ~week 16
Phase 1: host bridge. No TCP, no TLS, no driver inside Slider. Gmail works.
Phase 2: `virtio-net` + **smoltcp** (`no_std` Rust TCP/IP) + TLS. TLS is the
hard part.

The twist: there is no capability called "internet". Only narrow grants like
`net.gmail.read label=receipts`.

## 8. External access

An agent does not need a **browser**. It needs an **API**.

A browser renders HTML for humans. An agent wants
`GET https://gmail.googleapis.com/... → {"subject": ..., "from": ...}`.
Gmail, Calendar, Drive, GitHub all expose APIs. Slider will never contain
Chrome.

### Credentials

**An agent never sees a token.**

The user authenticates once, themselves, in their own browser, outside the
agent. The resulting token is held by the host bridge. The agent holds only a
**handle** — a reference meaning "permitted to read Gmail". It presents the
handle; the bridge attaches the real credential.

If an agent misbehaves or is compromised, the token cannot leak, because the
agent never held it. Revocation is one action.

### Sites with no API

A headless browser (Playwright) on the **host**, exposed as a capability
(`web.browse`, domain-scoped). The browser lives outside Slider; Slider
receives only results.

## 9. Inference

`infer()` is a syscall. No model ever runs inside the kernel.

```
  kernel: infer()
      ↓ virtio-serial (JSON)
  host bridge
      ├── dev   → Ollama, local Gemma 3 4B     → free
      └── demo  → AWS Bedrock, Gemma 4 31B     → credits
```

The kernel cannot tell the difference. One env var switches backends.

**Development runs on the local model.** During M9 the `infer()` path gets hit
thousands of times per day, and ~90% of those calls are debugging runs whose
output nobody reads. Burning cloud credits on that is pure waste.

Cloud is for demos and real agent runs, where reasoning quality matters.

### Bedrock notes

Gemma 4 landed on Bedrock in June 2026 — variants 31B, 26B-A4B (MoE), and
E2B. Native function calling, which matters: agents need structured tool
calls, not prose. Regions: us-east-1, us-east-2, us-west-2, eu-central-1.

**Use serverless on-demand (`InvokeModel` / `Converse`) only.** The Bedrock
Marketplace / SageMaker route bills **per hour** for a dedicated endpoint —
roughly $0.98/hr for a `g6.2xlarge`, about $700/month, *even when idle*. One
forgotten weekend clears the whole credit balance.

Two things to do before the first cloud call:
- set an AWS billing alert at $20 — credits run out silently and the card
  starts getting charged
- check the credit expiry date; AWS credits typically expire in 12 months,
  and that determines the schedule

Because the backend is pluggable, model choice is a *product* decision, not a
kernel one. Users can later supply their own Ollama, Bedrock, or Anthropic
credentials. That also answers the BYO-key question in §12.

## 9.5 Authoring agents — and the LangChain question

Writing an agent must be easy, or nobody writes one. The obvious answer is
"ship LangChain / LangGraph inside Slider". That does not work, and it turns
out not to be what is wanted anyway.

**Why it does not work:** they are Python. Running them inside Slider means
porting CPython — libc, VFS, threads, sockets, dynamic linking, signals. That
is 6-12 months *on top of* everything else in this document. It is the wall
every hobby OS hits.

**Why LangGraph is not needed anyway:** it exists because the OS underneath it
doesn't do these things. Slider does.

| LangGraph provides | Slider kernel already has |
|---|---|
| agent state machine | agent as a kernel primitive |
| checkpoint / resume | freeze + resume across reboot (M10) |
| retries, timeouts | scheduler + budget |
| step tracing | built-in audit trail |
| parallel agents | the scheduler |

LangGraph *simulates* these in Python because Linux offers none of them.
Hosting it on Slider would mean re-implementing the kernel's job in userspace.
So Slider's native API **replaces** LangGraph rather than hosting it.

### What we actually do

**1. LangChain runs on the host bridge (M9, free).** The bridge is already
Python. Its real value is the ~500 integrations — PDF loaders, parsers, Gmail
/ Notion / Slack connectors — not its orchestration. Those run host-side and
are reached from Slider as capabilities. Zero porting.

**2. `slider-sdk` — a familiar authoring API.** Shaped like LangGraph so its
users feel at home, but compiling straight down to kernel primitives:

```rust
agent("invoice-sum")
    .cap(fs::read("/work/invoices"))
    .cap(fs::write("/work/out"))
    .budget(rupees(80), minutes(15))
    .step("read",  |ctx| ctx.list("/work/invoices"))
    .step("think", |ctx| ctx.infer("total per client"))
    .step("write", |ctx| ctx.write("summary.xlsx"))
    .spawn();
```

The difference from LangGraph is not the shape — it is that `cap` and `budget`
are enforced by the **kernel**. A library can be talked out of its own limits
by the code it is running. A scheduler cannot.

**3. Third-party agent code — later.** If arbitrary untrusted agent code ever
needs to run natively, a **WASM runtime** is a far more tractable target than
a CPython port, and fits the capability model well. Deferred; not on the
critical path.

## 10. Milestones

| # | Deliverable | Target |
|---|---|---|
| M0 | Bootable kernel, "hello" in QEMU | day 1 |
| M1 | Serial logging, GDT/IDT, interrupts, panic handler | day 1-2 |
| M2 | Paging, frame allocator, heap | week 1 |
| M3 | Preemptive scheduler + async executor | week 2 |
| M3.5 | Framebuffer + bitmap font + PS/2 keyboard | week 2 |
| M4 | Capability table + syscall ABI | week 3 |
| M5 | Ring 3 + ELF loader → first userspace process | week 4 |
| M6 | Agent primitive: budget metering + kill switch | week 5 |
| M7 | Intent bus IPC | week 6 |
| M8 | `slider-shell` — the board UI, in userspace | week 7 |
| M9 | `infer()` + host bridge → an agent that thinks | week 8-9 |
| **M10** | **Freeze mid-execution, resume after reboot** | week 9-10 |

**M3.5 is deliberately early.** Being able to draw on screen makes everything
after it easier to debug, and it keeps motivation alive.

**M5 is the hardest single step.** First jump to ring 3: TSS, syscall
entry/exit, user page tables. Expect to be stuck for 2-3 days. That is normal.

**M10 is the demo that matters.** A metered agent, frozen mid-execution,
resuming after a reboot, is something Linux genuinely cannot do. Pick this
one to show people — not the boot screen.

## 11. Distribution

No `.exe`. Slider sits *below* the OS, so shipping a Windows binary would
contradict the premise.

| Artifact | Audience |
|---|---|
| **`slider.iso`** | Canonical. Real hardware and every VM. This *is* Slider. |
| **`slider.ova`** | Pre-configured appliance. Import, press start, done. |
| **Browser demo** | ~~First contact. Zero install, platform-neutral.~~ **Blocked — see below.** |

All three come from one kernel build. The OVA wraps the same ISO with
settings baked in; the web build needs hardware assumptions kept minimal
(serial + framebuffer only), which is good kernel hygiene anyway.

**In the OVA, enable the serial console.** It is off by default in VMs, and
Slider's early output goes to serial — without it users see a blank screen and
assume it crashed.

**The browser demo is blocked, and not by us.** No browser x86 emulator runs
64-bit guests. v86 lists "64-bit extensions" among the things it does not
implement and states plainly that 64-bit kernels are unsupported; Qemu.js is
the same; ktock/qemu-wasm has 64-bit guest support only "under discussion".

This was tried, not assumed. Under v86 the bootloader runs correctly — stages
load, the kernel and ramdisk land at the right addresses, the E820 map prints —
and then it dies at exactly the point it enables long mode. The symptom matches
the documented limitation precisely.

The only ways out are all bad: rewrite the kernel as 32-bit (which discards
`syscall`, the ring 3 setup, and most of the memory code), or wait for a 64-bit
capable wasm emulator. Until one exists, first contact is a recorded demo plus
the ISO — which is how most OS projects introduce themselves anyway.

**AWS AMI — deferred, and further than it looks.** Running Slider on EC2 would
be a genuine distribution path (connect from a browser, no VM setup). But EC2
Nitro does not speak virtio: storage is **NVMe** and networking is **ENA**, so
it needs two drivers that the QEMU/VirtualBox path never exercises. On top of
that, VM Import/Export validates the guest OS and rejects unrecognised ones.
This lands *after* the native-driver phase, not before. Also note AMI creation
runs a billable EC2 instance — easy to leave running.

QEMU stays a **development tool**, never shipped. `cargo run` → boots in
QEMU in seconds. Without it, every change means flashing a USB and rebooting,
which makes development impossible.

Real hardware needs **UEFI** (nearly everything post-2015). The `bootloader`
crate emits BIOS and UEFI images from one kernel, so this costs nothing if
both are built from day one.

## 12. Open questions

- **Who pays for inference** when a stranger runs Slider? Start with
  bring-your-own-key and a clean setup screen in the shell. Move to a hosted
  proxy only once people actually use it.
- **Filesystem choice** for the native phase — FAT32 is the default answer
  until there is a reason it isn't.
- **Agent memory** (§7) — the long-term store is unspecified and deliberately
  deferred to userspace.

## 13. Landscape

The positioning is taken. The kernel is not.

**Named it, but built userspace:**
- **/dev/agents** — ex-Android leadership (David Singleton, Hugo Barra),
  $56M seed at $500M, 2024. Literally "an operating system for AI agents",
  but it is a *cloud* coordination layer, not a kernel. Closest competitor by
  name.
- **AIOS** (Rutgers) — "LLM Agent Operating System": agent scheduler, memory
  manager, context manager. Closest in *concept*, but a Python layer on
  Linux. Open source — worth reading, the ideas are good.
- **Microsoft, Build 2026** — turning Windows itself into an agent platform.
  The most dangerous competitor, because they already ship on ~1.5B machines.

**Academia has formally acknowledged the problem:**
- **AgenticOS workshop** — 1st at ASPLOS 2026, 2nd at SOSP 2026, on OS design
  for AI agents. A good signal: the problem is real and unsolved. Worth
  reading, and worth *submitting to* — this project sits squarely in scope.

**Prior art to steal from (not competitors — textbooks):**
- **seL4** — formally verified capability microkernel; the gold standard for
  the capability model.
- **Fuchsia / Zircon** — capability-based, shipping in production.
- **Redox OS** — mature Rust microkernel; the closest code reference.

**The real competitor nobody names:** `Linux + Firecracker + a scheduler`.
It is what everyone actually runs today. It is boring, it works, and it is
deployed. Firecracker microVMs boot in ~125ms with solid isolation. Slider has
to be *better* than that, not just cooler.

**The gap:** nobody has built a kernel where the agent is the first primitive
— where capability, budget, and kill switch live *inside* the scheduler rather
than bolted on above it. Everyone is layering on Linux.

**The risk, stated honestly:** that may be precisely because layering on Linux
is good enough. The counter is to build the one demo that is impossible up
there — M10.

## 14. Stack

- **Rust**, `no_std`, target `x86_64-unknown-none`
- **`bootloader` crate** (pure Rust) — no C toolchain, cleanest on Windows.
  Limine was the alternative: more features and better UEFI/framebuffer
  support, but a heavier setup.
- **QEMU** for the dev loop
- **smoltcp** for the native network phase
- **Python** for the host bridge

### Prerequisites (not yet installed)

```
winget install --id Rustlang.Rustup -e
winget install --id SoftwareFreedomConservancy.QEMU -e
```

`git` and `gcc` are already present. `rustc`, `cargo`, `rustup` and
`qemu-system-x86_64` are all missing as of 2026-07-23. A fresh shell is
needed after installing, for PATH.

---

## Planned layout

```
slider/
  kernel/          no_std kernel, x86_64-unknown-none
  shell/           slider-shell, userspace UI
  bridge/          host-side Python bridge (inference, net, browser)
  boot/            BIOS + UEFI image build
  DESIGN.md        this file
```
