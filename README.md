# Slider

An agent-native operating system.

Traditional OSes schedule *processes*. Slider schedules *agents* — with
capabilities, budgets, and a kill switch that lives in the scheduler instead
of on top of it.

```
SLIDER                                    today: ₹340 left

  RUNNING
  ▸ mail-triage      sorting inbox           2m14s   1.2k tok  [mail.read]
  ▸ csv-report       140/200 files           0m31s   0.4k tok  [fs.read:/data]

  SLEEPING
  ▹ backup-watch     wakes 02:00             slept 6h ago

  >_ _
```

**Status:** M10 — the last milestone. An agent checkpoints its progress and its
budget, the machine is powered off mid-job, and on the next boot the agent comes
back where it left off. This is the thing Linux does not give you for free, and
the reason the whole kernel exists.

Two runs of the same image. The first is killed partway; the second resumes:

```
RUN 1  (fresh boot, then power cut at 60/200)
  [ring3] batch: starting fresh
  [ring3] batch: 20/200 (checkpointed)
  [ring3] batch: 40/200 (checkpointed)
  [ring3] batch: 60/200 (checkpointed)
  ── power off ──

RUN 2  (next boot)
  [boot] restored batch       3 ticks, 0 tokens, 4 app bytes
  [ring3] batch: resumed from a checkpoint
  [ring3] batch: 80/200 (checkpointed)
  ...
  [ring3] batch: 200/200 (checkpointed)
  [ring3] batch: complete
```

The agent did not restart. It continued from 60, and it came back carrying the
CPU budget it had already spent — the kernel persisted that alongside the
agent's own progress bytes, keyed by agent, through the [host bridge](bridge/).
Checkpointing is a capability (`persist`); an agent without it cannot save.

Everything earlier still holds under it:

```
  [audit] invoice-sum   infer  25 tok  (25/2000 used)   # thinks, metered
  [ring3] invoice: model replied
  [audit] mail-triage   infer -   DENIED (no infer capability)   # cannot think
  [sched] KILLED runaway — faulted outside its address space     # cannot escape
```

The shell holds `ui.framebuffer` and `observe` and nothing else — it cannot
read a file, spawn an agent, or reach the network. If it panics it takes the
screen and nothing more; the agents keep running and the kernel can restart it.
Contrast a desktop, where the shell dying is the session dying.

```
SLIDER
an agent-native operating system   -   M8, shell in ring 3

AGENTS                state           budget
shell                 running         system, no limit
invoice-sum           done            5/400 ticks
mail-triage           done            4/400 ticks
runaway               KILLED fault    1/40 ticks

>_ █
```

The prompt is live: keystrokes reach the shell through a `SYS_KEY` syscall, and
it draws the line itself.

Agents live in [`user/`](user/src/main.rs): compiled separately, shipped beside
the kernel as a ramdisk, parsed by the kernel's ELF loader. Data the kernel
reads, not code linked into it.

Three of them share one CPU. Each is granted a narrow slice of the filesystem
and nothing else. `runaway` is granted nothing, never stops on its own, and
reaches straight into the kernel heap with no syscall at all:

```
[sched] spawn invoice-sum   ring 3, budget 400 ticks, caps: fs.read:/work/invoices, fs.write:/work/out
[sched] spawn mail-triage   ring 3, budget 400 ticks, caps: fs.read:/mail
[sched] spawn runaway       ring 3, budget  40 ticks, caps: none

  [ring3] invoice: started
  [audit] invoice-sum   read  /work/invoices/inv-001.txt   ok
  [ring3] mail: started
  [audit] mail-triage   read  /mail/inbox/001.txt          ok
  [ring3] runaway: started, will not stop on its own

  [ring3] BLOCKED reaching Ok(VirtAddr(0x444444440000))
  [ring3] page is mapped without USER_ACCESSIBLE
  [ring3] program terminated by the CPU, not by policy
[sched] KILLED runaway — faulted outside its address space

  [audit] invoice-sum   write /work/out/summary.txt        ok
  [audit] invoice-sum   write /work/invoices/forged.txt    DENIED
  [audit] invoice-sum   read  /secrets/.env                DENIED
  [audit] mail-triage   read  /work/invoices/inv-001.txt   DENIED
```

`runaway`'s next line would have logged `STILL ALIVE - NOT CONTAINED`. It never
ran. Note also that `invoice-sum` may write `/work/out` but not `/work/invoices`
one directory across, and that no ELF segment is both writable and executable.

Agents reach each other only where they were introduced. `invoice-sum` holds
`send:mail-triage` and nothing else — `runaway` is running the whole time, and
as far as this agent can tell it does not exist:

```
  [ring3] mail: waiting for an intent          <- blocked, burning no budget

  [audit] invoice-sum   send  mail-triage      ok
  [ring3] invoice: handed the total to mail-triage
  [audit] invoice-sum   send  runaway          DENIED
  [ring3] invoice: cannot address runaway

  [ring3] mail: got an intent from
  [ring3] invoice-sum
  [ring3] total=60500
```

The board, drawn on the framebuffer from scheduler state:

```
SLIDER
an agent-native operating system      v0.1.0 - M6

AGENTS            state          budget    capabilities
invoice-sum       done            4/400    fs.read:/work/invoices, fs.write:/work/out
mail-triage       done            2/400    fs.read:/mail
runaway           KILLED fault    1/40     none

11 ticks elapsed at 100 Hz

>_ █
```

Read [DESIGN.md](DESIGN.md) for the architecture, milestones, and reasoning.

Three agents share one CPU. Each is granted a narrow slice of the filesystem
and a tick budget, and nothing else. `runaway` is granted nothing at all, has
no exit condition, and never yields — the agent stuck retrying a malformed
input at 2am. It reaches nothing, and it is stopped anyway:

```
[sched] spawn invoice-sum   budget 400 ticks, caps: fs.read:/work/invoices, fs.write:/work/out
[sched] spawn mail-triage   budget 400 ticks, caps: fs.read:/mail
[sched] spawn runaway       budget  40 ticks, caps: none

  [audit] invoice-sum   list  /work/invoices               ok
  [audit] invoice-sum   read  /work/invoices/inv-001.txt   ok
  [audit] mail-triage   read  /work/invoices/inv-001.txt   DENIED
  [audit] invoice-sum   read  /secrets/.env                DENIED
  [audit] invoice-sum   write /work/out/summary.txt        ok
  [invoice-sum]  total = 60500
  [audit] runaway       read  /secrets/id_rsa              DENIED
[sched] KILLED runaway — budget exhausted after 40 ticks
```

And the board, drawn from scheduler state on the framebuffer:

```
SLIDER
an agent-native operating system      v0.1.0 - M4

AGENTS            state       budget      capabilities
invoice-sum       done         3/400      fs.read:/work/invoices, fs.write:/work/out
mail-triage       done         2/400      fs.read:/mail
runaway           KILLED      40/40       none

85 ticks elapsed at 100 Hz

>_ █
```

## Why

An agent running on Linux today has your entire account's permissions. It can
read `~/.ssh`, it can `rm -rf`, it can burn your API credits overnight — and
the kernel has no idea an agent is running at all. It just sees `python3`.

Slider makes the agent a kernel primitive:

- **No ambient authority** — an agent touches only what it holds a capability
  for. Everything else doesn't exist for it.
- **A real kill switch** — killing an agent means the scheduler stops running
  it. It cannot block or ignore that.
- **Tokens as a kernel resource** — metered like CPU and RAM.
- **Agents outlive reboots** — freeze mid-execution, resume tomorrow.

## What it is not

Not a desktop. No browser, no games, no media, no daily-driver ambitions.
It's a control room for agents, not a place you work yourself.

## Build

Prerequisites:

```
winget install --id Rustlang.Rustup -e
winget install --id SoftwareFreedomConservancy.QEMU -e
```

`rust-toolchain.toml` pins nightly and pulls the `x86_64-unknown-none` target
plus the `rust-src` and `llvm-tools` components automatically. Nightly is
required because `extern "x86-interrupt"` is still unstable, and interrupt
handlers cannot be written without it.

```
cargo run -p boot                     # build kernel + agent + disk images
cargo run -p boot -- run              # ... and boot it in QEMU
cargo run -p boot -- run --headless   # serial only, no window
```

QEMU does not need to be on PATH; the runner looks in the usual install
locations. Quit with ctrl-a x.

## Layout

```
kernel/   the kernel: scheduler, capabilities, syscalls, console, ELF loader
user/     a ring 3 agent, its own workspace — different target, different flags
boot/     builds both, wraps them into bootable images, and builds the ISO
bridge/   the host side of infer() and checkpointing
```

## Running it somewhere real

`cargo run -p boot` produces three artifacts in `target/`:

| Artifact | For |
|---|---|
| `slider.iso` | The distributable. UEFI only — see below. |
| `slider-uefi.img` | Raw UEFI disk image |
| `slider-bios.img` | Raw BIOS disk image, for pre-UEFI machines |

`slider.iso` is a **hybrid image**: an ISO 9660 filesystem with an El Torito
UEFI entry, plus a GPT hidden in the 32 KiB system area that ISO 9660 reserves
and ignores. One file, two identities — attach it as a CD and firmware follows
El Torito; write it to a USB stick and firmware finds the GPT and its EFI system
partition. Both paths are tested.

**Real hardware.** Write `slider.iso` to a USB stick with
[balenaEtcher](https://etcher.balena.io/) or Rufus (DD mode), boot from it, and
disable Secure Boot — the bootloader is unsigned.

**VirtualBox / VMware / UTM.** New VM, type "Other/Unknown 64-bit", **enable
EFI**, attach `slider.iso`, 256 MB RAM is plenty. Enable the serial port if you
want the kernel log; the board renders on the screen either way.

**QEMU.** `cargo run -p boot -- run` handles this, including the COM2 socket the
bridge connects to.

> If you are testing UEFI in QEMU by hand: firmware caches its boot order in the
> NVRAM vars file. One failed boot can leave it stuck on PXE, and every later
> attempt then fails for a reason that has nothing to do with the image. Start
> from a fresh copy of `edk2-i386-vars.fd` when a boot mysteriously will not
> take. This cost hours to find.

### What does not work

- **Legacy BIOS from the ISO.** The bootloader's stage 1 assumes a 512-byte
  sector hard disk; a CD gives it 2048. Use `slider-bios.img` on USB instead.
- **USB keyboards on real hardware.** Input is PS/2 only (DESIGN.md §6). The
  board renders and agents run, but typing needs an xHCI driver that does not
  exist yet. Every VM emulates PS/2, so this only bites on bare metal.
- **Any storage or network device.** There are no drivers. The host bridge
  stands in, over serial, which means bare metal gets the board and the agents
  but not `infer()` or checkpointing.

## License

TBD
