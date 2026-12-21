#!/bin/sh
# Enable the repository's git hooks (clean-room scan, DCO + Conventional Commits, pre-push main & signature guard).
set -e
git config core.hooksPath .githooks
chmod +x .githooks/*
echo "git hooks enabled: .githooks/pre-commit (clean-room wall), .githooks/commit-msg (DCO + Conventional Commits), .githooks/pre-push (main & signature guard)"
