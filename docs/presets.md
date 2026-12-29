# Presets

**Who this is for:** anyone who wants ready-made agents, or wants to share their own.

A preset is one YAML file that adds a set of agents: their prompts, their tool
permissions, and who may ask whom. It can also bring a container with the programs they
need. Installed agents are ordinary agents. Edit or delete them on the Agents page like
any other.

## Installing one

```bash
darkwire preset install examples/presets/code-review.yaml
darkwire preset install https://example.com/code-review.yaml
```

It prints every prompt and permission, then asks before it saves. In the web UI, use
**Agents**, then **Install a preset**.

- **The agents use your default agent's model.** A preset cannot name a model or a
  provider, so each new agent copies those from the default one. It copies the
  [environment](environments.md) too, unless the preset brings [its own](#a-container).
- **An agent that already exists is not touched** unless you say so: `--replace` in the
  terminal, **Replace and install** in the browser. A replaced agent keeps its own model,
  takes everything else from the preset, and loses its [exec rules](tools.md). The same
  goes for an environment with the preset's id.
- **If `darkwire serve` is running** when you install from the terminal, choose **Reload
  app** in its menu. Do it before you save a setting in the browser, because that save
  writes the server's own copy of the file.

There is no uninstall. DarkWire keeps no record of which preset an agent came from. Delete
its agents, then its environment in Settings if it brought one.

## Making one

The easy way is to let Claude write it. The repository carries a Claude skill,
[`darkwire-preset`](../.claude/skills/darkwire-preset/SKILL.md). It holds the whole
format, so it works anywhere:

```bash
mkdir -p ~/.claude/skills/darkwire-preset
curl -fsSL https://raw.githubusercontent.com/therezor/darkwire/main/.claude/skills/darkwire-preset/SKILL.md \
  -o ~/.claude/skills/darkwire-preset/SKILL.md
```

Then ask Claude Code for "a DarkWire preset that writes release notes". Inside a clone of
this repository the skill is already there.

To write one by hand, start from
[`code-review.yaml`](../examples/presets/code-review.yaml), or
[`shell-check.yaml`](../examples/presets/shell-check.yaml) for one with a container. Check
it as you go:

```bash
darkwire preset check my-preset.yaml
```

`check` changes nothing and exits `1` on a preset that could not be installed, so it also
works in CI.

## The format

```yaml
schema: darkwire.preset/1
id: code-review
version: 1.0.0
label: Code review
description: Reads a change and reports the real problems.
agents:
  reviewer:
    label: Code reviewer
    systemPrompt: |
      You are {{name}}. You review code in {{workspaceRoot}}. You never change it.
    tools:
      read: allow
      grep: allow
      exec: ask
    subagents:
      - id: test-runner
        prompt: Ask it to run the tests.
        permission: allow
  test-runner:
    systemPrompt: You run the tests and report what failed.
    tools: { exec: ask, kill: allow }
```

| Agent key           | Default  | Notes                                                                        |
| ------------------- | -------- | ---------------------------------------------------------------------------- |
| `systemPrompt`      | required | Replaces the built-in prompt. Takes its [placeholders](prompts.md).          |
| `label`             | the id   | The name shown in the UI.                                                    |
| `tools`             | none     | `allow`, `ask` or `deny` by [tool name](tools.md). A tool not listed is off. |
| `subagents`         | none     | `id`, `prompt`, `permission`. Each id must be another agent in the preset.   |
| `maxToolIterations` | built-in | Tool rounds in one turn.                                                     |
| `temperature`       | yours    | 0 to 2. Left out, the agent uses your default agent's.                       |
| `reasoningEffort`   | yours    | Left out, the agent uses your default agent's.                               |

The preset itself also takes `environment`, covered [below](#a-container).

An unknown key is an error, so a preset that asks for a model or a network says so rather
than installing without it. The largest preset is 256 KiB.

## A container

Without an `environment` block, commands run where your default agent's do. That is
usually this machine, with whatever happens to be installed. With one, they run in a
container the preset chose:

```yaml
environment:
  image: ghcr.io/you/release-tools@sha256:…
  prompt: |
    Debian 13. git, gh and jq are installed. There is no network.
  limits: { memoryMb: 1024, cpus: 2 }
```

| Key               | Default  | Notes                                                              |
| ----------------- | -------- | ------------------------------------------------------------------ |
| `image`           | required | `name@sha256:<digest>`, in a registry anyone can pull from.        |
| `prompt`          | required | What the image holds. The agents read it, so name the tools in it. |
| `limits.memoryMb` | 512      | Memory. The container's `/tmp` counts against it.                  |
| `limits.cpus`     | 1        | CPUs, 0.1 or more. Docker refuses more than the machine has.       |

Installing it saves an ordinary [environment](environments.md) named after the preset's
`id`, and every agent in the preset runs there, whoever asks it. It needs Docker or Podman.
The image is downloaded the first time a command runs, which can take a few minutes.

- **There is no network.** Allow it on the agent's page if the work needs it. Installing a
  newer version turns it off again.
- **The hardening is DarkWire's default** and a preset cannot loosen it: user 1000, no
  capabilities, a read-only system. Only the workspace and a 64 MB `/tmp` can be written to.

To make an image that works under those limits:

- Include `/bin/sh`, `setsid` and `tail`. Alpine, Debian and Ubuntu images have all three.
- Set `ENV HOME=/tmp` if a program writes to its home folder.
- Install everything while building it. Nothing can be installed later.
- Build for both `linux/amd64` and `linux/arm64` if you mean to share it.

```bash
docker buildx build --platform linux/amd64,linux/arm64 -t ghcr.io/you/release-tools:1 --push .
docker buildx imagetools inspect ghcr.io/you/release-tools:1   # prints the digest
```

## What a preset may not do

A preset is a prompt from somebody else. Four rules hold however it arrives:

- **It may `allow` only what a new agent is allowed:** the file tools, `todo`, `memory`,
  `skill` and `kill`. `exec`, `automation`, the web tools and every MCP or extension tool
  can be `ask` at most. Raise one yourself after installing, if you trust it.
- **It may not loosen its container.** It picks an image and a budget. It cannot add a
  network, a device, a host folder, a variable or a capability.
- **It may not hide text.** Control characters, zero-width spaces, text-direction
  overrides and invisible tag characters are refused, because a model reads what you
  cannot see.
- **It is fetched like any other untrusted address:** `https` only, public addresses
  only, and capped in size. See [Security](security.md).

None of this judges what a prompt says. An installed agent can read and change files in
its workspace, so read the prompts before you say yes.
