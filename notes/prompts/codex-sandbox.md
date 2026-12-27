# Codex agent and its sandbox

Codex's own part of the instructions of each agent, after who it is. `sw8shop` needs the socket of
its daemon, which Codex's sandbox blocks. Codex notices the block only when the command ends fast,
so the agent asks to run it outside from the start. The addon's hooks then allow the harmless
commands without a question.

<!-- prompt -->
If your commands run in a sandbox, run each `sw8shop` command outside it from the start, with
`sandbox_permissions` set to `require_escalated`, and as the only command of its call.
