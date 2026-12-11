#!/usr/bin/env node
// Sharded frontend state integration suite entrypoint.
// Domain suites live under scripts/frontend-state-tests/ and share the JSDOM
// + headless Firefox harness in scripts/frontend-state-harness.mjs.
import './frontend-state-tests/01-bans-and-dashboard.mjs';
import './frontend-state-tests/02-members-and-settings.mjs';
import './frontend-state-tests/03-browser-layout.mjs';
import './frontend-state-tests/04-cases-and-rules.mjs';
import './frontend-state-tests/05-commands-and-lists.mjs';
import './frontend-state-tests/06-owner-servers-and-cases.mjs';
import './frontend-state-tests/07-owner-ops.mjs';
import './frontend-state-tests/08-deletions-and-ui.mjs';
