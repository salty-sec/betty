# Contributing to Betty

Thank you for wanting to help. You don't need to be an expert, and you don't need to write code. This page says what
helps most, how to send a change, and the few rules there are.

## Ways to help

- **Try your engine or model.** This is the most useful thing that takes the least time. Run `betty check -p
  YOUR-PROFILE`, then add a row to [docs/compatibility.md](docs/compatibility.md) or paste the output in an issue. We
  can't own every graphics card, so your result tells us something we can't find out ourselves.
- **Report a bug.** Say what you did, what you expected and what happened. The form asks for the rest.
- **Improve the documentation.** If a step confused you, it will confuse the next person. A single better sentence is
  a welcome pull request.
- **Write code.** Small fixes can go straight to a pull request. For anything larger, please [open an
  issue](https://github.com/salty-sec/betty/issues) first, so that nobody spends a weekend on something that doesn't
  fit. [docs/SPEC.md](docs/SPEC.md) says where Betty is going, and [docs/decisions](docs/decisions/README.md) why
  things are the way they are. Those can change, but in the open: propose it rather than changing it quietly.

If you found a way around the sandbox or the approvals, don't open an issue. [SECURITY.md](SECURITY.md) says how to
report it privately.

## Using AI tools

**You are welcome to use AI tools, and you have to say so.** Betty is a program for working with AI models, and much
of it was written with their help, so it would be odd to forbid them. What we ask is that everybody can see where a
change came from.

**Say it in the pull request.** The form has a place for it. Two things are enough:

1. **which tool or model** you used, such as "Claude Code" or "Qwen 4 through Betty";
2. **what it did**: wrote the code, wrote the tests, drafted the documentation, found the bug, wrote the description.

For example: *"The fix is mine. Qwen 4, through Betty, wrote the two tests, and I changed the second one."*

This goes for code, tests, documentation, and the text of issues and reviews. A spelling checker, or an editor that
completes the word you were typing, doesn't need mentioning. If you aren't sure, mention it. It is never held against
a change.

**You answer for what you send.** Whoever wrote the first draft, it is your contribution. So please:

- read all of it, and be able to explain why it is the way it is;
- run it, and run the checks below. "The model says that it works" isn't a test;
- answer questions in a review yourself, rather than passing them to a model and its answer back to us;
- keep it to what the change is about. Models like to tidy up things that nobody asked about.

A pull request that hides its use of AI, or that its author clearly hasn't read, will be closed.

## Sending a change

1. Fork the repository and make a branch from `main`.
2. Make the change, with a test that fails without it wherever that is possible.
3. Run the same checks that GitHub will run:

   ```sh
   cargo fmt --all --check
   cargo clippy --all-targets -- -D warnings
   cargo test
   ```

   [BUILDING.md](BUILDING.md) explains how to set up, and what each of these does. They need no graphics card and no
   model.
4. If you changed what Betty does, change its page in `docs/` too. If you made a choice that somebody may wonder about
   later, add a short record to [docs/decisions](docs/decisions/README.md).
5. Open a pull request to `main` and fill in the form. A maintainer reads every one before it is merged. One change
   per pull request makes that much quicker.

## What we look for

- **Small and readable.** Betty is meant to be read by the people who use it. Clear code beats clever code.
- **Any model, any engine.** Nothing may depend on one vendor. The prompt and the tools never name a model, a company
  or Betty itself.
- **Every word of the prompt counts.** A local model reads the tools' descriptions before each session, so keep them
  short.
- **Safe by default.** Nothing that a project brings along may loosen what Betty does until the person says that they
  trust that project.
- **The core stays pure.** `betty-core` opens no connections and starts no programs, so that all of it can be tested
  with a scripted model.
- **Written for people.** Documentation uses full sentences that say what a step does and why.

[AGENTS.md](AGENTS.md) has the same rules in more detail, for people and for the coding agents they use.

## Two things to be careful with

**Personal details.** Issues, logs and pull requests are public. Before you paste a session, look through it for keys,
passwords, names, addresses and file paths that say more than you want. In examples, use invented ones, such as
`/home/you/project` and `192.168.1.50`.

**Other people's code.** Send only what you wrote yourself, or what has a licence that allows it; say where it came
from and keep its notice. This holds for code that a tool wrote for you as well. Please don't send anything taken from
proprietary agents.

## The licence of what you send

Betty is under the [Apache License 2.0](LICENSE). By sending a contribution you agree that it is published under that
licence, and you confirm that you have the right to do so. You keep the copyright to your own work.

## Being decent to each other

Be patient and kind, assume that the other person means well, and argue about the work, never about who did it.
Insults, harassment and discrimination aren't tolerated, and maintainers may remove comments or people for them.
