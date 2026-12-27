<p class="tether-logo">
  <img class="on-light" src="media/logo-light.svg#gh-light-mode-only" alt="">
  <img class="on-dark" src="media/logo-dark.svg#gh-dark-mode-only" alt="">
</p>

# Tether

**Run agents you don't trust on infrastructure you do.**

Tether wraps an agent you already have. Every model call, tool call and
policy decision is checked against a policy and recorded in one append-only
trace. Then you can replay the run exactly, at no cost, and see what a new
prompt or policy would have changed.

- New here: [Getting started](getting-started.md), five minutes to a trace.
- Have an agent: [Wrapping your agent](wrapping-your-agent.md), one
  environment variable or two call sites.
- A run is going the wrong way: [Steering a run](steering.md), a note, a
  raised budget, a fork from any step.
- Writing rules: [Policy reference](policy-reference.md).
- Every command: [Command reference](cli.md).

Source, issues and releases are on
[GitHub](https://github.com/chizy7/tether). Install:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/chizy7/tether/releases/latest/download/tether-cli-installer.sh | sh
```

Tether is a harness, not a framework: it runs agents, it does not build
them. It has nothing to do with the stablecoin of the same name.
