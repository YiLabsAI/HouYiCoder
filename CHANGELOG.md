# Changelog

All notable changes to this project are documented in this file.

The format follows Keep a Changelog, and this project follows Semantic
Versioning.

## [0.1.0] - 2026-12-19

### Added

- A Rust session host that owns trust, state, and tool execution while
  terminal, editor, and headless clients connect through a versioned
  JSON-RPC protocol with sequenced frames and resume cursors.
- Detached session hosts with attach, list, fork, and retention cleanup
  workflows, plus an ACP bridge for editor clients.
- An append-only session log with checkpoint replay, session resume, and
  SHA-256 hash-chained records for every state transition.
- Cache-aware context planning with warm-prefix compaction, demand
  paging for oversized content, durable overflow recovery, and measured
  context and trajectory views.
- A two-tier permission gate with workspace trust, shell effect
  analysis, and native sandboxing on macOS Seatbelt, Linux Landlock, and
  Windows Job Objects.
- Reversible file edits with prepared and committed snapshots,
  restoration from the sandbox and rewind panes, and isolated git
  worktrees for child agents.
- Extension support for Agent Skills, lifecycle command hooks, MCP tool
  servers, LSP language servers, and repository instruction files.
- Three-scope durable memory for user, project, and local knowledge,
  with recall available to future turns.
- An interactive terminal client with transcript, footer, and pane
  regions, a live slash-command palette, trajectory timelines, task and
  agent views, multiple glyph grades, and synchronized frame rendering.
- Provider configuration for OpenAI-compatible endpoints, model
  discovery, credential helpers, and OS credential stores.
