# Codex agent renamed

The Codex addon sends this text as a message from the user when it starts an agent whose name
changed since its conversation last ran. Codex keeps the developer instructions that a
conversation began with, so a resumed conversation still has the old name from sw8shop's
`notes/prompts/agent-identity.md` until its next compaction.

- `{name}`: the agent's new name in the project.

<!-- prompt -->
Your name in this sw8shop project is now "{name}". Use it from now on.
