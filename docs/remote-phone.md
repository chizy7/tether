# Watching a run from your phone

A run that stops to ask a person does not have to wait for that person to
be at the laptop. `tether-link` is a small program that runs beside the
daemon and lets a paired phone watch runs, answer the asks a policy raised,
halt a run, and resume a halted one. From 0.8 it also serves the requests
that [steer a run](steering.md): a note, a budget amend, a fork and a
launch.

> **Where this stands.** `tether-link` and both protocols are in this
> repository and tested end to end against a small relay and a stand-in
> phone. The phone app and the hosted relay are built in a separate, closed
> repository and are not released yet. Until they are, this page describes
> what the app will do against the link as it is today, and the commands
> below need a relay address that you have been given, or the test relay
> in [Trying it on one machine](#trying-it-on-one-machine).

![On the left a terminal prints a pairing QR code and its link; on the right the app in the iOS simulator pairs by typing the six-digit code, shows the run in its fleet list, and at step 5 gets a notification and an Approve screen for the agent's rm, with the rule that asked and what the call would touch](media/phone.gif)

The recording is the app in the iOS simulator against a relay on the same
machine. It stops at the question: the answer, and the signed
`policy.answer` it leaves in the trace, are not in it yet.

## The four pieces

```text
phone app  <-->  relay  <-->  tether-link  <-->  the daemon (tetherd)
```

- **The daemon** runs your agents, as it always has.
- **`tether-link`** runs on the same machine. It reads each run's trace and
  shows the phone a summary of it, one line per step.
- **The relay** passes messages between the link and the phone. Both dial
  out to it, so nothing listens on your machine and no port is opened.
- **The phone** is paired with the link once, by scanning a code.

What the link shows is read from the trace every time. It keeps no copy of
a run and writes nothing to one.

## Install

`tether-link` is a separate binary and is not in the release archives yet.
Build it from a checkout:

```sh
git clone https://github.com/chizy7/tether && cd tether
cargo build --release -p tether-link
export PATH="$PWD/target/release:$PATH"
```

## Pair a phone

```sh
tether-link pair --relay wss://<the relay's address>
```

The terminal shows a QR code, and under it the same thing as a line of text
starting `tether://pair#` for a phone that cannot scan. Scan it with the
app. The phone then shows six digits. Type them into the terminal.

That is the whole confirmation: there is no yes or no to press. The digits
come from the encrypted handshake the two have just made, so they match
only if the phone in your hand is the one the link is talking to. On a
match the phone is paired. On anything else nothing is paired and you run
`pair` again for a new code. A code is good for ten minutes and for one
phone.

The relay's address is needed the first time only. The link remembers it.
A `wss://` relay has to show a certificate from a public certificate
authority: the link carries its own list of them and does not read the
machine's.

## Serve

In the project whose runs you want to reach:

```sh
tether-link serve
```

It serves the current directory, the one holding `.tether`. Name others
with `--project <dir>`, once for each. Leave it running; it reconnects to
the relay by itself.

The link reaches runs through the daemon, and the daemon by default exits
ten seconds after its last run ends or halts. A halted run can only be
resumed from the phone while its daemon is there, so tell the daemon to
stay:

```sh
export TETHER_IDLE_SECS=0
tether run --policy tether.toml -- python agent.py
```

The phone covers the runs the daemon holds: agents using the SDKs, and
`tether run -- <command>`. A `tether run --script` run does not go through
the daemon and does not appear.

## What you can do from the phone

**Watch.** The list of runs, and for each run its steps as they happen:
what kind of step it was, a title such as `Edit src/main.rs` or
`Run cargo test`, what it cost, and whether it was asked about or denied.
The detail of a step, and the content behind it, are fetched when you open
it.

**Answer an ask.** When a rule says `action = "ask"`, the phone is shown
the call, the rule that asked, how long is left, and an estimate of what
the call would touch. You allow or deny, with a note if you like. On a
deny the note is part of what the agent is told.

**Halt** a run that is going somewhere you do not like.

**Resume** a halted run. If it halted because nobody answered an ask, the
resume carries your answer to that ask.

If the phone is not connected when an ask is raised or a run halts, it
gets a notification instead.

**Steer.** From 0.8 the link also takes four signed requests: a note for
the run's agent, a change to one budget limit, a fork of a run from the end
of a step, and a launch of a program the project's `tether.toml` names.
Each goes through the run's policy and is recorded with the device that
signed it. [Steering a run](steering.md) says what each does and what a
phone is not given; the link's side is tested against a stand-in phone, and
the app's screens for it are not built yet.

## What the trace records

An answer from a phone is signed on the phone, with a key that was made
there at pairing and does not leave it. The link checks the signature
before the answer reaches the daemon, and the trace keeps it:

```sh
tether inspect .tether/run_*.jsonl
```

The `policy.answer` line says `link:<device>` where an answer at the
terminal says `operator`, and carries the device, the signature and its
algorithm, and the note. Which device answered, and that it was that
device, can be checked later from the trace and the device's public key in
`devices.json`. The fields are in the [trace format](TRACE_FORMAT.md).

## What a phone cannot do

- It cannot change a policy. There is no message for it. It can change one
  budget limit of a run that is going, if the policy does not refuse
  `tether.budget.amend`, and the trace records that it did.
- It cannot run a command it chose. Nothing a phone sends becomes a command
  line: an answer is a yes or a no about a call the policy already asked
  about, a halt and a resume name a run, and a launch names a table of the
  project's `tether.toml`, whose command line is the file's. The task a
  launch carries reaches the program in its environment and is put into no
  argument.
- It cannot answer for a call the policy did not ask about, or allow what a
  rule denied.
- An answer cannot be used twice. Each ask is sent with a one-time value
  that the signed answer must carry; a copy of an old answer is refused.

## What the relay can see

The phone and the link encrypt to each other, and the relay passes on what
it cannot read. It sees:

- which link and which phone are paired, and when each is connected;
- how much is sent and when;
- for a notification, its kind (an ask, a run's state) and a key used to
  replace an older notification with a newer one, which starts with the
  run's id.

It does not see run content: no prompts, no tool calls, no paths, no
commands, no answers. A notification's content is sealed to a key that
only the phone holds.

One thing is plain text by design and is off unless you turn it on in the
app, per device: a Live Activity on the lock screen. It is limited to a
state, a step count, the spend and its cap, and how many asks are waiting,
with no names in it. The link does not send these yet.

## Devices

```sh
tether-link devices
tether-link devices revoke <device id>
```

A revoked phone is dropped by a running `serve` within a second, and the
relay is told to stop passing messages to it. The relay tells the phone, if
it is connected.

It works the other way too. When a phone is unpaired from the app, or the
relay no longer has the pairing, the link is told and `tether-link devices`
lists the phone with `unpaired` and when. The link then reads nothing from
that phone and sends it no notification. It keeps the phone's record and
keys and deletes nothing, because the relay's word is all it has that the
phone asked for this. If the relay lists the phone again, as after a fault
at the relay, the mark comes off by itself and the phone is let back in.
Otherwise pair the phone again, or remove it with `revoke`, which is the
only removal that lasts.

If the relay speaks another major version of the relay protocol than the
link does, `pair` and `serve` stop and say to update `tether-link`. A
difference in the later numbers of the version is not a problem.

The link keeps its files in `~/.config/tether-link` (or `$TETHER_LINK_DIR`,
or `--config-dir`), readable by you only: its own identity, the paired
devices' public keys, and a count of notifications sent. Deleting the
directory forgets every paired phone on this machine.

The link talks to the daemon with the operator credential the daemon
writes beside its socket, `.tether/operator.token`. Anyone who can read
that file can answer for any run in the project, so it is created readable
by you only. Keep it that way.

## Trying it on one machine

The repository has a relay for testing, the one the link's own tests use.
It routes between a link and a phone and does nothing else: no TLS, no
accounts, nothing kept when it stops, and no notification ever leaves it.
It is for building an app against the link, and not a relay to run for
anyone.

```sh
cargo run -p tether-link --example loopback_relay
```

It listens on `127.0.0.1:8787` and says what it sees: who connects, each
pairing, and each notification it was asked to send, with the sealed bytes
in hex. Then, in a project:

```sh
tether-link pair --relay ws://127.0.0.1:8787
export TETHER_IDLE_SECS=0
tether run --policy tether.toml -- python agent.py
tether-link serve
```

An app in the iOS simulator reaches `127.0.0.1` as the machine itself
does. For a phone on the same network, listen on every interface and give
the address the phone is to use, which is what goes in the QR code:

```sh
cargo run -p tether-link --example loopback_relay -- \
    --listen 0.0.0.0:8787 --url ws://192.168.1.20:8787
```

That is plain `ws://`, which an app has to be built to allow. Stopping the
relay forgets every pairing made through it: when `serve` reaches the new
one, it marks each phone as unpaired. Pair again.

It checks a phone's token as a real relay does. A phone shows the relay
a secret of its own making in every hello, 43 to 128 characters, and is
refused without one. From its first pairing the relay takes that device
id only with that token, until the phone's last pairing is removed. It
keeps the token itself, in memory, where a real relay keeps a hash.

Two flags are for testing what a client does with a relay of another
protocol version. `--protocol-version 1.0.0` makes this relay one: it
refuses every client of today's version. Add `--no-version-check` and it
lets them in and answers with that version, which tests the client's own
check.

To test with no relay and no link at all, `proto/remote-vectors.json` and
`proto/remote-session-vectors.json` hold the exact bytes of a pairing, a
session, a sealed notification and every signature.

## More

- The commands: [`tether-link` in the command reference](cli.md#tether-link).
- The design, both protocols and the exact bytes a phone signs:
  [Remote](REMOTE.md).
