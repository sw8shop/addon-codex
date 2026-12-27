# Codex for sw8shop

Runs OpenAI Codex as an agent of sw8shop, with its chat, its questions, its conversations and calls, and plans new
projects with it. It uses the Codex that you have installed, with your own login.

It is an official addon of [sw8shop](https://github.com/sw8shop/sw8shop), which runs a team of AI agents in a project folder, and it belongs to that project.
[Its page in the docs](https://sw8shop.com/docs/addons/codex/) says how to use it.

## Build and test

You need a Mac with Apple silicon or Windows on x64, and Rust.

```sh
cargo build
cargo test
```

The tests in `tests/` run on a Mac against a stand-in for Codex, so they need no account.

To make the package that sw8shop installs, clone sw8shop with `--recurse-submodules`. This repository is its submodule
`addons/codex`, and "Build from source" in the README there says how to pack one addon.

[`package/`](package/) holds the manifest, [`src/`](src/) the program. [`notes/prompts/`](notes/prompts/) holds the built-in prompts.

## Licence

[MITNC-1.0](LICENSE), also called MIT + NO CLAUDE
