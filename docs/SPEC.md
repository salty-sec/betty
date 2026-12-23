# Betty and Shannon v2: the spec

The design as agreed on 2026-12-20, kept with the code.

## Summary

Betty is a new open source agent harness, written in Rust, that replaces Claude Code under Shannon. It has every
Claude Code feature and every Shannon tool, and it uses less memory and a shorter opening prompt. Shannon v2 becomes
a user interface only, rebuilt on Tauri, and is the first app built on Betty. Both start as private repositories
under salty-sec and go public once they are polished.

| Question | Decision |
| --- | --- |
| Capability bar | Everything Claude Code does, written as our own code. Claude Code is proprietary, so it can't ship with Shannon or be built on. |
| Models | Local models first. Cloud APIs (Anthropic Messages, OpenAI-style) as an option. |
| Compatibility | Open standards on every side: an OpenAI-compatible API for engines, MCP for tools, an open protocol so any app or editor can drive it. Nothing tied to one vendor. |
| Licence | Apache License 2.0, with a `NOTICE` file. It was MIT until 2026-12-23; [decision 0015](decisions/0015-apache-2-0-with-a-notice.md) says why it changed. |
| Platforms | Linux first, Mac nice to have, no Windows. Betty is a tool for testing optimization. |
| Shannon's shell | Try Tauri in place of Electron. |
| Subagents | Only when another machine is free to take them. On a lone device, none. |
| Finding machines | Betty finds other machines on the same network by itself; machines can also be listed in a config file. |
| Memory | Across sessions, important lasting facts only. |
| Sandbox | On by default, with a switch for full access. |
| Name | Betty, after Betty Shannon. |
| Old Shannon | Its own project, going on independently. Betty work makes no fixes to it. |
| Done bar | Betty replaces Claude Code under Shannon for daily work, nothing missing, plus all our own features, and lighter. |

Two more requirements: any model on any engine must work plug and play, proven by tests, and the readmes and build
guides are written for people to read, not as terse instructions for an agent.

## The layers

| Layer | What it is | Talks down through |
| --- | --- | --- |
| Shannon v2 | The desktop app: conversation, approvals, diffs, preview, context gauge, sessions, settings. UI only. | Betty's protocol (JSON lines over stdio, plus ACP) |
| Betty | The agent: the loop, tools, permissions, sandbox, memory, checks, goals, subagents, compaction, metrics. | OpenAI chat completions, Anthropic Messages, OpenAI Responses |
| Engines | Strata (our fork), Basalt, llama.cpp server, vLLM, Ollama, cloud APIs. | Not ours to change, except Strata |

What moves down from Shannon into Betty: the proxy fixes (effort mapping, image stripping, exact tool calls, the
cache-miss alarm, holding requests during a server restart), the work checks, the notebook, goals and their judge,
and the MCP tools. Any other app built on Betty then gets them too.

## Done bar for version one

- [ ] Every Claude Code feature in the feature list works on Betty.
- [ ] Every tool Shannon offers today works on Betty, plus VMs, page search and syntax checks for C, TypeScript, Java and Rust.
- [ ] The same sessions use less memory and a shorter opening prompt than Claude Code under Shannon (baseline: Claude Code ~220 MB a session and 17,244 opening tokens; Electron ~400 MB, measured 2026-11-13).
- [ ] The conformance tests pass on Strata, Basalt, llama.cpp server, vLLM and Ollama, each with at least one model that isn't Qwen 4.
- [ ] Someone who has never seen the repo can build Betty and Shannon v2 from the readmes alone.
- [ ] The maintainers' play tests (a small game and a real repository task) pass on Qwen 4 through Strata.

## Architecture

- **Core:** the loop, messages, events, tools and approvals as interfaces, the prompt folder and the session log. No network or processes inside, so it is tested against a scripted model.
- **Model clients:** one per API, plus parsers for tool calls that models write as text.
- **Tools:** the built-ins, Shannon's tools, and an MCP client and server.
- **Front ends:** a terminal mode for people, a JSON-lines mode for apps like Shannon, and ACP for editors such as Zed and JetBrains. The JSON-lines protocol starts from an earlier prototype's version 0 and grows to cover approvals with options, questions, plans, goals and memory.
- **Config:** plain files for settings, model profiles, prompts, skills, hooks and MCP servers, so most changes need no rebuild.

## Features

| Area | Betty does | Comes from |
| --- | --- | --- |
| Core tools | Run commands (foreground and background, with stop), read, write, edit, search files, a todo list | Claude Code, earlier prototype |
| Approvals | Ask, allow once, allow for the session, rules; permission modes (default, accept edits, plan, full access) | Claude Code, Shannon's adapter |
| Plan mode | Look and plan without changing files, then hand the plan over for a go-ahead | Claude Code |
| Questions | Ask the user a question with options | Claude Code |
| Subagents | Delegate to another machine's server when one is free | Claude Code, earlier experiments |
| Skills | Instruction folders loaded through a Skill tool, in the open Agent Skills format | Claude Code; found in testing: skills only work through a tool |
| Hooks | Before and after tool calls, on finish, on compaction | Claude Code |
| Checks | After each edit: syntax and page errors for Python, JavaScript, TypeScript, C, Rust, Java, shell, JSON. On finish: the project's check must have run after the last change and passed | Shannon's hooks, extended |
| Goals | Run until a goal is met, judged by the same model, with loop detection and limits | Shannon |
| Notebook | Short working notes kept through compaction | Shannon |
| Memory | Lasting notes across sessions | New |
| Compaction | Summaries past a threshold, as a continuation of what the server already read | Earlier prototype, Shannon's proxy |
| Resume and rewind | Saved sessions, carry on, cut back to a request, undo | Claude Code, earlier prototype |
| Pictures | Images in requests, read on image files, screenshots from tools; notes instead for models without vision | Earlier prototype, Shannon |
| Effort | Low, medium, high, mapped to each engine's own words | Shannon's proxy |
| Page tools | look_at_page, read_page, click, type on files and localhost pages | Shannon |
| Web | web_search and web_get (SearXNG and a page reader), asking first | Shannon, earlier experiments |
| VMs | Throwaway Ubuntu VMs: new, start, stop, snapshot, revert, run, put, screen, internet switch | Shannon |
| Python | One interpreter per conversation that keeps its state | Shannon |
| Serial | Open, send, read a serial port, every byte logged | Shannon |
| MCP | Client for stdio and HTTP servers; Betty's own tools are served the same way | Earlier prototype, Shannon |
| Server care | Start and stop commands, crash restart, holding requests while a server comes back | Shannon |
| Cache care | Tool calls sent back exactly as written, keys in the model's order, an alarm when the server's cache stops matching | Earlier prototype, Shannon's proxy |

## Models and engines

Any model on any engine that speaks an open API works with Betty, and a test suite proves it.

- **Three API clients:** OpenAI chat completions (streamed), Anthropic Messages and OpenAI Responses.
- **Tool calls in every shape:** structured calls from the server, and the text shapes models write when the server doesn't parse them, typed by each tool's schema.
- **Model profiles as data:** context size, reply limit, vision, effort words and chat template quirks live in plain files. A new model needs a file, not a build.
- **A conformance suite:** fixed requests (plain reply, streamed reply, one tool call, parallel calls, a tool error, an image, a long context, a cut-off reply, cache reuse) run against a live server, with a pass or fail per check.
- **A compatibility table:** each engine and model tried, the version and date, which checks pass. First targets: Strata, Basalt, llama.cpp server, vLLM, Ollama; cloud: Anthropic and an OpenAI-style API.
- **Cloud is optional:** a cloud API is one more engine profile with a key. Nothing in Betty needs the internet.

## Safety

Commands run in a sandbox by default: they see the system read-only, write only inside the project, and get no
network unless allowed. A switch gives full access when the user chooses to let Betty work on its own.

- **On Linux:** Landlock and seccomp for files and system calls, a network namespace for the network, with bubblewrap where it's present. Ubuntu's `bwrap-userns-restrict` profile blocks nested sandboxes, so Betty checks first and says plainly what to change.
- **On Mac (later):** the system's own sandbox profiles.
- **No silent fallback:** if the sandbox can't start, Betty says so and asks before running anything outside it.
- **Approvals stay:** outside the sandbox, or in full access, the permission mode decides what asks first.
- **VMs for anything risky:** installs and system changes go to a throwaway VM, with no network unless asked.
- **What the model reads is data:** text in files, pages and command output never counts as an instruction.

## Memory

Betty keeps lasting notes across sessions: only durable, important facts. "My favorite color is red" is a good note;
"today I saw a raspberry" is not.

- **Two scopes:** notes about the user, kept for every project, and notes about one project, kept in that project.
- **Plain files:** Markdown the user can read and edit, one file per subject, with a short index the model reads at the start.
- **A save rule in the prompt:** save what will still matter next week; update a note rather than add a second one; never save passwords or keys.
- **The notebook stays:** working notes for one conversation, separate from lasting memory.
- **The user is in charge:** Shannon shows the notes and lets the user change or delete any of them.

## Subagents

Subagents run only when another machine is free to take them. On a single device running one model, Betty offers no
subagents and the main agent does the work itself.

- **Why:** on 2026-12-19, plan mode's subagents queued on one server and re-read their openings 9 times, about 11 minutes lost.
- **Nodes:** Betty finds model servers on the same network by itself, and also reads a list from a config file. Each node has its model, context and whether it's busy.
- **The rule:** the Agent tool is offered only while at least one other server is free. Each subagent goes to its own server.
- **When a node drops:** its subagent's task comes back to the main agent with a note.

## Measurement

- **Per call:** tokens read and cached, tokens written, time to first token, reading and writing speed, why the reply stopped.
- **Per session:** a JSON-lines log, enough to resume, replay without a GPU, and compare.
- **`betty bench`:** task suites (the car game, repo tasks, Shannon's checks) run against a model and scored.
- **Experiments as data:** prompts, tool wording and tool sets live in files.
- **Footprint:** Betty reports its own memory and opening-prompt size.

## Shannon v2

A Tauri app: the React interface carries over, the back end is Rust, and the page runs in the system's web view.
It does no agent work of its own; it drives Betty, one Betty process per session.

- **Keeps:** the conversation, diffs, approval cards, questions and plans, the live preview, the context gauge, sessions and search, the Running tab, voice input, palettes and companions, the command palette, settings, model profiles with start and stop.
- **Drops:** the Claude Code process, the proxy and the hooks; their jobs move into Betty.
- **First check:** on Linux the web view is WebKitGTK. A small build checks the glass and blur, the live preview, voice input and the microphone, and the fonts before the full port. If WebKitGTK fails a must-have, Shannon stays on Electron and only the agent moves to Betty.

## Lessons kept

| Lesson | Evidence |
| --- | --- |
| Send tool calls back byte for byte, keys in the model's order | Sorted keys made Strata re-read 21K tokens (earlier prototype) |
| Size the reply to the room left, and say plainly when a reply was cut off | A cut-off reply looked like broken JSON (earlier prototype) |
| Trim old output in one sweep; compact as a continuation | Keeps the server's prefix cache warm |
| Never name a model, vendor or the harness to the model | Models claimed to be another model until the prompt stopped naming one (2026-11-29) |
| Models use the tools in their list and forget prompt-only instructions | Found in testing, 2026-11-06 |
| A short opening is speed on local hardware; load tools and skills when needed | Same task: 56 s on an earlier prototype (3.1K opening) vs 4 min 43 s on Claude Code (15.3K), 2026-12-19 |
| Never send images to a server without vision | One image fails every later request |
| Chat templates need care with mid-conversation system messages | A model dropped tool calls after a system block (2026-12-19) |
| Guard against reasoning loops | One reply ran 15,342 thinking tokens; time limits and reply caps help |
| Judge quality by play tests, not one-shot tests | A model that runs its page fixes errors a one-shot test counts against it |

## Docs and building

The readmes and how-tos are written for a person to read and understand, in full sentences.

- **README:** what the project is, why it exists, what it needs, how to build and run it, and where to go next.
- **BUILDING.md:** every step to compile from source, the versions needed, what each step does and why, and what to do when a step fails.
- **Protocol docs:** the JSON-lines protocol and ACP support, with examples.
- **Adding a model or engine:** how to write a model profile and run the conformance suite.
- **Decision records:** why each big choice was made.
- **Checked by a newcomer** before version one is called done.

## Milestones

1. **Repos and skeleton:** the two repos, MIT licence, README, BUILDING.md, CI, the core loop with a scripted model.
2. **Talks to any engine:** the three API clients, model profiles and the conformance suite.
3. **Claude Code's features:** tools, approvals and modes, plan mode, questions, skills, hooks, compaction, resume and rewind, pictures, effort, MCP, the sandbox.
4. **Shannon's tools and ours:** checks for eight languages, goals, notebook, memory, page tools, web, VMs, Python, serial, server care.
5. **Shannon v2 on Tauri:** the WebKitGTK check first, then the port, driving Betty.
6. **Across machines and the bench:** subagents on free nodes, network discovery, `betty bench`, then the done bar and the maintainers' play tests.

## Choices made while writing (can change)

- Betty speaks the Agent Client Protocol beside its own JSON-lines protocol.
- Project instructions come from AGENTS.md; a CLAUDE.md is read as a fallback.
- An importer brings over Claude Code's existing skills, hooks and MCP config, kept outside the core.
- Rust across both repos, so they share the protocol's types.
