# HershyOS

An agent-native operating system.

Traditional operating systems schedule *processes*. Slider schedules *agents* —
each carrying a capability set and a budget the kernel enforces from underneath.

```
SLIDER
an agent-native operating system   -   M10, resumable agents

AGENTS                state           budget
shell                 running         system, no limit
invoice-sum           done            6/400 ticks
mail-triage           done            5/400 ticks
runaway               KILLED fault    1/40 ticks
batch                 done            10/100000 ticks

>_ █
```

## Why

An agent running on Linux today has your entire account's permissions. It can
read `~/.ssh`, it can `rm -rf`, it can burn your API credits overnight — and the
kernel has no idea an agent is running at all. It just sees `python3`.

Every guardrail we have — sandboxes, allowlists, confirmation prompts — sits
*beside* the agent, in the same trust domain. Untrusted, model-generated
behaviour needs enforcement *below* it.

Isolation alone is not the point; Docker has that. The novel part is the
governance underneath: **budget, kill, resume, audit**, inside the kernel rather
than bolted on above it.

## The four claims, and the proof

Everything below is from one real boot.

**An agent cannot reach past its capabilities.** `invoice-sum` may write
`/work/out`. One directory across is refused, and so are the secrets.

```
[audit] invoice-sum   write /work/out/summary.txt        ok
[audit] invoice-sum   write /work/invoices/forged.txt    DENIED
[audit] invoice-sum   read  /secrets/.env                DENIED
[audit] mail-triage   read  /work/invoices/inv-001.txt   DENIED
```

**An agent cannot escape.** `runaway` holds nothing, never stops on its own, and
reaches into the kernel heap with no syscall at all. Its next line would have
logged `STILL ALIVE - NOT CONTAINED`. It never ran.

```
[ring3] BLOCKED reaching Ok(VirtAddr(0x444444440000))
[ring3] page is mapped without USER_ACCESSIBLE
[ring3] program terminated by the CPU, not by policy
[sched] KILLED runaway — faulted outside its address space
```

**Thinking is metered.** The model reads the two files the kernel allowed and
answers; the spend is debited. An agent without the capability cannot call it.

```
[audit] invoice-sum   infer  91 tok  (91/2000 used)
[ring3] invoice: model replied
[ring3] 2 invoices, total amount: $60500.
[audit] mail-triage   infer -   DENIED (no infer capability)
```

**Agents survive the power going out.** `batch` checkpoints its progress *and*
its spent budget. Cut power at 60/200; the next boot resumes at 80, still
carrying the CPU it had already used.

```
RUN 1  (power cut at 60/200)          RUN 2  (next boot)
  batch: starting fresh                 [boot] restored batch  3 ticks, 0 tokens
  batch: 20/200 (checkpointed)          batch: resumed from a checkpoint
  batch: 40/200 (checkpointed)          batch: 80/200 (checkpointed)
  batch: 60/200 (checkpointed)          ...
  ── power off ──                       batch: 200/200 — complete
```

Agents also reach each other only where they were introduced. `invoice-sum`
holds `send:mail-triage` and nothing else — `runaway` runs the whole time and,
as far as this agent can tell, does not exist.

## How it is built

The kernel stays small: only what is required for **trust**. Everything else is
an ordinary ring 3 process.

The shell is one of them. It renders the board above from the framebuffer mapped
into its own address space, holding `ui.framebuffer` and `observe` and nothing
else — it cannot read a file, spawn an agent, or reach the network. If it
panics it takes the screen and nothing more. Contrast a desktop, where the shell
dying is the session dying.

Agents live in [`user/`](user/src/main.rs): compiled separately, shipped beside
the kernel as a ramdisk, and parsed by the kernel's ELF loader. Data the kernel
reads, not code linked into it.

Anything Slider cannot do itself — inference, checkpoint storage — travels over
one serial port to a [host bridge](bridge/). The syscall ABI above that does not
change when a real driver replaces it, which is why `infer()` works now rather
than after a TCP stack exists.

Read [DESIGN.md](DESIGN.md) for the architecture and the reasoning behind it.

## Status

M0–M10 complete: boot, paging and heap, a preemptive scheduler with budgets and
a kill switch, framebuffer and keyboard, capabilities with an audit trail, ring 3
with an ELF loader, per-agent address spaces, an intent bus, the shell in
userspace, `infer()` with token metering, and checkpoint/resume across a reboot.

## Build

```
winget install --id Rustlang.Rustup -e
winget install --id SoftwareFreedomConservancy.QEMU -e
```

`rust-toolchain.toml` pins nightly and pulls the target and components it needs.
Nightly is required because `extern "x86-interrupt"` is still unstable, and
interrupt handlers cannot be written without it.

```
cargo run -p boot                     # kernel + agent + disk images + ISO
cargo run -p boot -- run              # ... and boot it in QEMU
cargo run -p boot -- run --headless   # serial only, no window
```

QEMU does not need to be on PATH; the runner looks in the usual places. Quit
with ctrl-a x.

For `infer()` and checkpointing, run the bridge alongside it:

```
cd bridge && python bridge.py --backend groq --connect 127.0.0.1:4555
```

`mock` needs nothing installed. `groq` is a free tier with no credit card.
See [bridge/README.md](bridge/README.md).

## Running it somewhere real

`cargo run -p boot` produces three artifacts in `target/`:

| Artifact | For |
|---|---|
| `slider.iso` | The distributable. UEFI only. |
| `slider-uefi.img` | Raw UEFI disk image |
| `slider-bios.img` | Raw BIOS disk image, for pre-UEFI machines |

`slider.iso` is a **hybrid image**: an ISO 9660 filesystem with an El Torito
UEFI entry, plus a GPT hidden in the 32 KiB system area that ISO 9660 reserves
and ignores. One file, two identities — attach it as a CD and firmware follows
El Torito; write it to a USB stick and firmware finds the GPT and its EFI system
partition. Both paths are tested.

**Real hardware.** Write `slider.iso` to a USB stick with
[balenaEtcher](https://etcher.balena.io/) or Rufus in DD mode, boot from it, and
disable Secure Boot — the bootloader is unsigned.

**VirtualBox / VMware / UTM.** New VM, type "Other/Unknown 64-bit", **enable
EFI**, attach `slider.iso`, 256 MB RAM.

> Testing UEFI in QEMU by hand: firmware caches its boot order in the NVRAM vars
> file, and one failed boot can leave it stuck on PXE — every later attempt then
> fails for a reason that has nothing to do with the image. Start from a fresh
> copy of `edk2-i386-vars.fd` when a boot mysteriously will not take.

## What does not work

- **Legacy BIOS from the ISO.** Stage 1 assumes a 512-byte-sector hard disk; a
  CD gives it 2048. Use `slider-bios.img` on USB instead.
- **USB keyboards on real hardware.** Input is PS/2 only. The board renders and
  agents run, but typing needs an xHCI driver that does not exist yet. Every VM
  emulates PS/2, so this only bites on bare metal.
- **Storage and network devices.** There are no drivers; the host bridge stands
  in over serial.
- **In a browser.** No browser x86 emulator runs 64-bit guests — v86 says so
  explicitly, and qemu-wasm has 64-bit support still under discussion.
- **Multiple CPUs.** Single core only; the syscall stacks are global.

Two known weaknesses, both commented in the code: an unmapped user pointer
faults in ring 0 and halts the kernel (a denial of service, not an escape — real
kernels carry a fixup table), and tick accounting is approximate because ticks
arriving with interrupts disabled are lost.

## Layout

```
kernel/   scheduler, capabilities, syscalls, ELF loader, bridge transport
user/     ring 3 agents and the shell — its own workspace, different target
boot/     builds both, wraps them into disk images, builds the ISO
bridge/   the host side of infer() and checkpointing
```

## License

Apache 2.0 — see [LICENSE](LICENSE).
