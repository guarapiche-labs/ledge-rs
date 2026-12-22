#!/bin/sh
# Enable the repository's git hooks (clean-room scan, Agent-Session-ID trailer, DCO + Conventional Commits, pre-push main & signature guard).
set -e
git config core.hooksPath .githooks
chmod +x .githooks/*
echo "git hooks enabled: .githooks/pre-commit (wall lock + clean-room wall), .githooks/prepare-commit-msg (wall lock + Agent-Session-ID trailer), .githooks/pre-applypatch (wall lock), .githooks/commit-msg (DCO + Conventional Commits), .githooks/pre-push (main & signature guard)"
