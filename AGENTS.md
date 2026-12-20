# ox

## Rust build artifacts

For ox agent-managed Rust verification, the built-in **Rust build artifacts**
policy in `crates/ox-engine/src/prompt/agents.rs` overrides the global worktree-local
target rule. Use the policy's checkout-specific directory under `/tmp/.cargo/ox`
for worktrees and temporary verification copies; keep the main checkout's normal
Cargo target and release path unchanged.
