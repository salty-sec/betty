# 0007: In the default mode, commands that run inside the sandbox don't ask

Decided 2026-12-20, milestone 3.

## What

In the default mode, a command runs without asking when it will run inside a working sandbox, where it can write
only inside the project and the temporary folder and has no network. A command asks first when it would run outside
the sandbox: when the sandbox is switched off, or couldn't start. Changes made with Betty's file tools (`write`,
`edit`) still ask in the default mode. `sandboxed_commands = "ask"` in the settings makes every command ask.

## Why

The spec says the sandbox is on by default, and that "outside the sandbox, or in full access, the permission mode
decides what asks first". The sandbox is the guard for commands: a command inside it can't touch anything outside
the project, can't reach the network, and can't get around either. Asking before every `cargo test` on top of that
costs the person a question each time and protects nothing the sandbox doesn't, and on a local model, a session of
many small steps would mostly be waiting on the person.

File edits still ask because they are the changes a person most wants to see before they happen, with the lines
shown, and because the accept-edits mode exists for people who don't.

## Cost

A command inside the sandbox can still change or delete files inside the project without asking. Version control is
the safety net for that, and the person can choose `sandboxed_commands = "ask"`, plan mode, or ask and deny rules
for particular commands. Dillon can reverse this default with one line if he prefers the stricter one.
