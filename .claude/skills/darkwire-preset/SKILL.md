---
name: darkwire-preset
description: Write a DarkWire preset, a single YAML file that adds a set of ready-made agents (prompts, tool permissions, delegation, and a container with the programs they need) to a DarkWire install. Use when someone asks for a DarkWire preset, agent pack, agent team or agent template, wants to share or package their DarkWire agents, or has a preset that `darkwire preset check` refuses.
---

# Writing a DarkWire preset

A preset is one YAML file. Installing it adds its agents to a DarkWire install as
ordinary agents, which the person can then edit or delete.

This file is all you need. It works without the DarkWire source.

## Steps

1. **Find the job.** What should the agents do, on what files, and what must they never
   do? If the request already says, start. Ask one question at most.
2. **Choose the fewest agents.** One is usually right. Add a second only when it needs
   different permissions, or reads so much that it would crowd the first one's context.
3. **Give each agent the fewest tools** that finish its job.
4. **Decide where commands run.** Most presets need nothing here. Add
   [a container](#a-container) only when an agent runs programs the person may not have.
5. **Write the prompts**, using the rules below.
6. **Save it** as `<id>.yaml` and run `darkwire preset check <id>.yaml`. Fix what it
   reports and run it again until it passes.
7. **Tell the person** how to install it, and which tools will ask first.

If `darkwire` is not on this machine, say the check was not run, and go through
[the list at the end](#before-you-hand-it-over) by hand.

## The file

```yaml
schema: darkwire.preset/1
id: release-notes
version: 1.0.0
label: Release notes
description: Turns merged work into release notes a user can read.

agents:
  editor:
    label: Release editor
    systemPrompt: |
      You are {{name}}. You write release notes in {{workspaceRoot}}.

      1. Ask the historian what changed since the last release.
      2. Group the changes: Added, Changed, Fixed, Removed.
      3. Write one line for each, about what a user will notice.
      4. Save the notes to `RELEASE.md`.

      Leave out refactors and test changes. Never invent a change.
    tools:
      read: allow
      write: allow
      edit: allow
    subagents:
      - id: historian
        prompt: Ask it what changed between two versions. Name both.

  historian:
    label: Historian
    systemPrompt: |
      You are {{name}}. You read git history and report it. You change nothing.

      Answer with one line per change: the commit, and what it did.
      If a commit message is unclear, read the diff before you describe it.
    tools:
      read: allow
      grep: allow
      exec: ask
    maxToolIterations: 25
```

### Preset keys

| Key           | Required | What it is                                                 |
| ------------- | -------- | ---------------------------------------------------------- |
| `schema`      | yes      | Always `darkwire.preset/1`.                                |
| `id`          | yes      | 1 to 40 lowercase letters, digits and hyphens.             |
| `agents`      | yes      | Agent id to agent. At least one.                           |
| `version`     | no       | Your version, as text. Raise it when you publish a change. |
| `label`       | no       | The name people see.                                       |
| `description` | no       | One sentence, shown before installing.                     |
| `environment` | no       | [A container](#a-container) to run commands in.            |

### Agent keys

| Key                 | Required | What it is                                                       |
| ------------------- | -------- | ---------------------------------------------------------------- |
| `systemPrompt`      | yes      | The agent's whole prompt. It replaces DarkWire's own.            |
| `label`             | no       | The name people see, and what `{{name}}` becomes.                |
| `tools`             | no       | Tool name to `allow`, `ask` or `deny`. A tool not listed is off. |
| `subagents`         | no       | Agents this one may ask: `id`, `prompt` and `permission`.        |
| `maxToolIterations` | no       | Tool rounds in one turn. Set it for an agent that could loop.    |
| `temperature`       | no       | 0 to 2. Leave it out: some models refuse it.                     |
| `reasoningEffort`   | no       | Leave it out unless the job needs more thought than usual.       |

Agent ids follow the same rule as the preset's `id`. `default` is taken. Choose ids that
will not clash with agents people already have: `release-editor` beats `editor` in a
preset you mean to share.

**No other key is accepted.** The model, provider, network and command rules belong to the
install. A new agent copies its model from the person's default agent, and starts with no
command rules. Never put a key, token, private address or home folder path in a preset.

## Tools

| Tool          | Does                                             | Most you may give |
| ------------- | ------------------------------------------------ | ----------------- |
| `read`        | Reads a file                                     | `allow`           |
| `ls`          | Lists a folder                                   | `allow`           |
| `grep`        | Searches file contents                           | `allow`           |
| `find`        | Finds files by name                              | `allow`           |
| `write`       | Creates or overwrites a file                     | `allow`           |
| `edit`        | Changes part of a file                           | `allow`           |
| `todo`        | Keeps a task list for a long turn                | `allow`           |
| `memory`      | Remembers things between sessions                | `allow`           |
| `skill`       | Opens an instruction sheet kept in the workspace | `allow`           |
| `kill`        | Stops a background command it started            | `allow`           |
| `exec`        | Runs a program                                   | `ask`             |
| `automation`  | Schedules a later turn                           | `ask`             |
| `web_fetch`   | Reads a web page                                 | `ask`             |
| `web_search`  | Searches the web                                 | `ask`             |
| anything else | A tool from an MCP server, `mcp_<server>_<tool>` | `ask`             |

`allow` runs without a question. `ask` waits for the person each time. The person can
raise a tool to `allow` after installing, so never work around the limit in the prompt.

- An agent that only reads gets no `write`, `edit` or `exec`.
- Give `kill` to an agent that has `exec`.
- Name an MCP tool only if the preset is built around that server, and say so in
  `description`. It does nothing until the person sets that server up.

## Delegation

An agent with `subagents` gets one extra tool for each, called `ask_<id>` with hyphens
turned into underscores. Do not list those under `tools`.

- The helper sees only the message it is sent, not the conversation. Tell the first
  agent, in its `systemPrompt`, what to put in that message.
- The helper's final answer is all that comes back. Tell the helper what to answer with.
- Helpers run one at a time, using their own tools and permissions.
- `subagents[].prompt` says **when** to ask that helper. One sentence.
- Every id must be another agent in the same preset.

## A container

Without this block, commands run where the person's default agent runs them, usually
straight on their machine. With it, every agent in the preset runs its commands in a
container. File tools such as `read` and `write` work on the same workspace either way.

```yaml
environment:
  image: koalaman/shellcheck-alpine@sha256:9955be09ea7f0dbf7ae942ac1f2094355bb30d96fffba0ec09f5432207544002
  prompt: |
    Alpine Linux with ShellCheck 0.11. The shell is ash, not bash.
    There is no network, so nothing can be installed.
  limits: { memoryMb: 512, cpus: 1 }
```

| Key      | Required | What it is                                                             |
| -------- | -------- | ---------------------------------------------------------------------- |
| `image`  | yes      | `name@sha256:<digest>` in a public registry. A tag is refused.         |
| `prompt` | yes      | What is installed, which shell, what is missing. The agents read this. |
| `limits` | no       | `memoryMb` (512) and `cpus` (1). Ask for what the work needs.          |

What every container gets, and a preset cannot change:

- **No network.** If the work needs it, say so in `description`: the person allows it on
  the agent after installing.
- **Nothing can be installed later**, and only the workspace and a 64 MB `/tmp` can be
  written to. Programs run as user 1000.

Picking the image:

- Prefer an official image that already has the program. It must contain `/bin/sh`,
  `setsid` and `tail`, which Alpine, Debian and Ubuntu images do. "Distroless" and
  "scratch" images do not work.
- **Never invent a digest.** Read it from the registry, and say so if you cannot:
  `docker buildx imagetools inspect <name>:<tag>` prints it on the `Digest:` line. Put the
  tag in a comment above `image`, so a reader knows what the digest is.
- If no image fits, write the person a short Dockerfile and tell them to build and push
  it, with `ENV HOME=/tmp` if a program writes to its home folder. You cannot finish the
  preset until it has a digest.
- Check that the program runs: `docker run --rm --user 1000 --read-only --tmpfs /tmp
--network none --entrypoint /bin/sh <image> -c '<program> --version'`.

Give `exec` to the agents that need the container, and tell the person they need Docker or
Podman.

## Writing the prompts

The prompt is sent on every request, often to a small model on the person's own machine.
Every line has to earn its place. Aim for under 40 lines.

- Start with who it is: `You are {{name}}.` Then the job in one sentence.
- Give the steps in order, numbered, when order matters.
- Say what the answer looks like: its shape, its order, its length.
- Say what it must not do, and what to do when it is unsure.
- Use short, direct sentences. Leave out praise, hype and long role-play.
- Do not explain the tools. DarkWire already sends each one's description.
- Permissions are enforced by `tools`, not by the prompt. Saying "never edit files" to an
  agent that has `edit` does not stop it. Take the tool away.

DarkWire fills in four placeholders. Write them exactly, with no spaces inside:

| Placeholder         | Becomes                         |
| ------------------- | ------------------------------- |
| `{{name}}`          | The agent's label               |
| `{{workspaceId}}`   | The workspace's id              |
| `{{workspaceRoot}}` | The workspace's folder          |
| `{{runtime}}`       | The operating system it runs on |

After your prompt, DarkWire adds its own sections on running commands, tool output,
memory, skills and the time. Do not write those yourself.

Write each prompt as a YAML block (`systemPrompt: |`), so quotes, colons and `{{` need no
escaping. Hidden characters are refused: no zero-width spaces, text-direction marks or
control codes.

## Before you hand it over

- `darkwire preset check <file>` passes, or you have said it was not run.
- Every agent has a job the others do not.
- No agent has a tool its steps never use, or steps that need a tool it lacks.
- Each `subagents` id exists in the file, and no agent names itself.
- Nothing in it is private to one person or machine.
- If it has a container, the digest came from a registry and the program ran in it.

Then give them the install command:

```bash
darkwire preset install release-notes.yaml
```

It shows every prompt and permission, then asks before it saves. The web UI does the same
under **Agents**, **Install a preset**. To share one, put the file at any `https` address
(on GitHub, use the Raw link) and install it from there.
