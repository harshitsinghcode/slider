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

**Status:** M5 — agents run in ring 3 behind a syscall gate. Capability checks
and budgets are no longer policy an agent could walk around; the hardware
enforces them. Next: an ELF loader, then agents move to userspace for good.

The proof, from a real boot. The ring 3 program reads a file it was granted,
is refused one it was not, then reaches for kernel memory with no syscall at
all — and the CPU, not a check in the kernel, ends it:

```
[user] entering ring 3
  [ring3] ring 3 reporting in
  [audit] ring3-demo    read  /work/invoices/inv-001.txt   ok
  [ring3] read ok, 35 bytes
  [audit] ring3-demo    read  /secrets/.env                DENIED
  [ring3] now reading kernel heap directly

  [ring3] BLOCKED reaching Ok(VirtAddr(0x444444440000))
  [ring3] page is mapped without USER_ACCESSIBLE
  [ring3] program terminated by the CPU, not by policy
[user] returned to ring 0
```

The program's next instruction would have logged `STILL ALIVE - NOT
CONTAINED`. It never ran.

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
cargo run -p boot           # build kernel + BIOS/UEFI disk images
cargo run -p boot -- run    # ... and boot it in QEMU
```

## License

TBD
