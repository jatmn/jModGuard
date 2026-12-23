# WebUI

The WebUI is a single-page admin app. On a laptop it is served by
**`jmodguard-api`** (feature `embed-ui`). On Bunny it is built files from `dist/frontend/`
on Storage/CDN; the API container stays private and the CDN forwards selected
paths to it. The dashboard never opens SQL from the browser. It calls the
API; the API (and the bot) open the database. If the CDN page loads while
the API is still starting, `POST /api/me` (and `GET /api/me`) returns `503` `{error:"not ready"}`
and the UI keeps waiting (up to eight minutes). Consecutive `502`/`504`,
failed fetches, or origin pulls that never complete stop after 90 seconds
of those failures so a bad origin rule is not an infinite spinner. After login,
the SPA loads guild configuration with `POST /api/guilds/{id}/config` (GET remains
for compatibility) so a CDN cannot reuse a cached settings document. `/login` and
`/oauth/callback` return an HTML wait page that reloads until axum can
redirect. OAuth CSRF lives in a cookie, so an API restart between Login
and Discord's return still completes the handshake.

Start `jmodguard-bot` once first so the database is migrated, then start
`jmodguard-api`. Both use the same local SQLite file or remote libSQL database.

## Public policy pages

[Privacy Policy](../crates/api/src/web/legal/privacy.html) is served at
`/privacy` and [Terms of Service](../crates/api/src/web/legal/terms.html) at
`/terms`. The API serves both pages and `/api/legal/style.css` in either build.
The pages return HTML without sign-in or JavaScript. Both pages and the dashboard
use the same public origin for navigation and styling. The API fills in the
operator details at request time. It also exposes them in the public
`GET /api/legal` response.

When the dashboard is hosted separately, forward `/privacy`, `/terms`, and
`/api/legal/style.css` from the public dashboard origin to the API. The policy
pages request the stylesheet on that origin even when
`window.JMODGUARD_API_BASE` is set. An existing `/api*` rule covers the
stylesheet. With narrower forwarding rules, add the exact stylesheet path.
See the [edge rule example](DEPLOY-BUNNY.md#5-point-api-paths-on-the-pull-zone-at-the-api-container).

Before registering the URLs with Discord, deploy the API and WebUI, then
request `/privacy`, `/terms`, and `/api/legal/style.css` on the public
dashboard origin without cookies. Check that both policy pages return their
own HTML with HTTP 200 and that the stylesheet returns HTTP 200 with a
`text/css` content type. Follow each page’s link to the other.

Fill in the API’s [`[legal]` configuration](CONFIGURATION.md#public-legal-details)
before publishing the policy URLs.

### Handling a deletion request

Moderators handle requests for their own server in **Deletions**; see
[deletion requests](DELETION-REQUESTS.md) for exactly what changes.

1. **Record request** with the requester's Discord user ID. The request waits
   for verification and is removed with its ID after 30 days if never confirmed.
2. Confirm that the requester controls that account, for example a direct
   message from it, then choose how in **Mark verified**. An entered ID alone
   is never enough.
3. **Preview what will be removed** shows counts for this server: directory
   entries, saved messages, cases about or naming them, history entries,
   evidence, warnings, ban-list and audit-log records. Names typed into notes
   are not detected; remove such a case with **Remove case record**.
4. **Confirm erasure**. The bot erases the data in the background; the status
   shows **In progress**, then **Complete** or **Needs attention** with the step
   that stopped. **Retry** resumes a stopped request. Discord moderation
   actions are not changed.
5. Open **Result for the requester** on a complete request and send that
   private text. It names counts and a reference, never the requester's ID or
   messages.

People who left a server or cannot sign in can still ask; the handler records
their ID. To cover every hosted server, the bot owner records one request in
**Deletions (all servers)**; server moderators never see it. Private evidence
cleanup that cannot run stops a request with **Needs attention**; follow the
[private evidence cleanup instructions](TENANT-RUNTIME.md#cases-history-and-evidence),
then **Retry**. For a correction instead of a deletion, edit the ban reason or
add a correction note to the case. The public policy explains the response
target, backups and how later Discord events can recreate entries.

### Privacy disclosure sources

- Session contents, sign-out, inactivity and restart are defined in
  `crates/api/src/web/mod.rs` by `store_login_session`, `logout`, `router`
  and `router_with_store`.
- Permission checks and token renewal use the session in
  `crates/api/src/web/mod.rs`. The Discord guild and member-role calls are in
  `crates/api/src/web/oauth.rs`.
- The in-memory store, `tower-sessions-memory-store`, is pinned in
  `Cargo.lock`. Its `MemoryStore::load` stops returning expired records. The
  API also expires its in-memory authentication state through
  `sweep_auth_sessions` in `crates/api/src/web/state.rs`.

## Getting and hosting the files

Build the website files from source before hosting or compiling the API's
default `embed-ui` feature (Bun 1.5.0):

```bash
bun install --cwd tools/webui --frozen-lockfile --ignore-scripts
bun run --cwd tools/webui build
```

Rebuild after editing `frontend/` or `tools/webui/`. Output is in
`dist/frontend/`, ignored by Git. GitHub Actions runs these steps before checks and
release packaging. The bot and API `--no-default-features` builds need no WebUI build.
Do not upload the unbuilt `frontend/` sources.

The generated files are:

| File | What it is |
|---|---|
| `dist/frontend/index.html` | the page |
| `dist/frontend/app.js` | the app |
| `dist/frontend/webui-runtime.js` | React and modules shared by both pages |
| `dist/frontend/style.css` | the look |
| `dist/frontend/administration/index.html` | owner Administration page: Updates |
| `dist/frontend/administration.js` | update controls and version display |

GitHub Actions also packages these files as an independent `jmodguard-webui` GHCR image. See [independent Bunny updates](BUNNY-UPDATES.md) for owner access, the Storage publisher, and rollout gates.
The public source install does not upload a separate frontend to Bunny; an operator chooses the initial hosting path.

| Dependency | Used for | Build decision |
|---|---|---|
| React and ReactDOM | Rendering and component lifecycle in the workspace and Administration | Both entry pages share one React runtime |
| Mantine Core and Hooks | Theme, panels, buttons, status badges, editor dialogs, native field composition, tables, tooltips, and Command Center controls | Bundle the used components and their CSS layers |
| Mantine Notifications | Transient status and error toast notifications across the workspace and Administration | Bundle the notifications host and its CSS layer |
| esbuild, es-module-lexer and jsdom | Build, module checks, and React/DOM regression tests | Build and test only |

`tools/webui/package.json` and its lockfile pin the exact versions.
`tools/webui/style.css` lists only the used Mantine CSS chunks in cascade order
(excluding unused layers such as `Combobox.layer.css`).
Core styles come before the components that build on them.
`frontend/controls.css` sets the compact control dimensions, shared states, and
the first-party `NativeSelect` chevron styling.
`frontend/style.css` defines the pale blue and dark slate palettes, the workspace
layout, and styles for app-specific views. `dist/webui-metafile.json` records
the build inputs and output contributions for auditing. The release ships the
built assets with library notices. Browsers fetch no external module server or
stylesheet. The generated bundle stays outside Git.

Both React entry pages mount once. `useSyncExternalStore` subscribes the roots
to immutable status snapshots from the API controllers. Synchronous controller
guards prevent duplicate submissions between awaits. Configuration drafts are
keyed by record, field, and save group. Partial saves retain sibling edits.
Retry retains the captured guild, tab, and membership. Leaving a dirty view
prompts before discarding drafts.

The shared appearance hook applies the resolved Light or Dark scheme to the
Mantine provider. API permissions, membership fencing, queued receipts and
moderation policy remain application logic. Mantine Modal handles focus
trapping and restoration, Escape, and outside dismissal. Workspace editors
use explicit native label associations and native browser input and select
behavior within Mantine components.

The workspace header shows the selected server's name. A check mark means
the server is set up. A clock means enrollment is pending. To switch servers,
click the server's icon in the rail. With a keyboard, press **Tab** until the
server has focus, then press **Enter** or **Space**. The dashboard prompts
before discarding unsaved changes.

Rule editor member search displays matches in a short list of buttons,
and role and channel pickers use native selects.

Both themes share one root-scaled desktop scale (`html { font-size: 106.25%; }`,
scaling proportionally with browser default font size and zoom) with ~15px
(`.875rem`) body text, ~32px (`1.875rem`) default controls, ~25.5px (`1.5rem`)
compact controls, 17px (`1rem`) card padding, ~13px (`.75rem`) section gaps and
~19px (`1.125rem`) KPI numerals at a 16px browser default. `--target-min` keeps
icon buttons and info tooltip triggers at least 24px, and controls share a
visible focus ring. On narrow or touch screens, default fields grow to `2.5rem`
(~42.5px at default browser text size).
Workspace tabs open with a single header line instead of hero cards; status
panels for loading, server discovery and configuration errors keep a compact
hero. The Command Center trend explainer opens from a focusable button.
The tooltip describes that button and appears on hover or keyboard
focus. It stays open while the pointer moves onto its text. Press Escape
to dismiss it from anywhere. `scripts/frontend-contrast-test.mjs` guards
the scale, focus ring, target sizes and colors; the browser check in
`scripts/frontend-state-test.mjs` measures Command Center at 1280×800.

Use the **same git tag or commit** as the bot and API when the page needs
new endpoints. CSS-only updates can ship without a new image.

**Self-host (one machine, [SETUP.md](SETUP.md)).** You do not copy these
files anywhere. After the frontend build above, a normal `jmodguard-api` build includes them and
serves them at `http://localhost:8080`.

**Bunny (first-class cloud path, [DEPLOY-BUNNY.md](DEPLOY-BUNNY.md)).**

1. Create a Bunny **Storage Zone**. The create form requires a primary
   region and at least one replication region; do not skip replication.
2. Put all six generated files at their paths in that zone. Serve the scripts
   with a JavaScript content type and keep `/administration/index.html` in its
   subdirectory. Upload the shared runtime before switching either HTML file.
3. Create a **Pull Zone** whose origin is that Storage Zone. The public
   admin site is either the Pull Zone `*.b-cdn.net` hostname or an owned domain/subdomain
   you add on that zone. Use that same host for `JMODGUARD_WEB_BASE_URL` and
   the Discord OAuth redirect.
4. Point `/api*`, `/login*`, `/logout*`, `/oauth*`, and `/health*` on that Pull
   Zone at the API container with **Override Origin URL** (`OriginUrl`) to
   the API endpoint Pull Zone host (you must create a CDN endpoint on the
   API container's port in the app first; sticky sessions are set on that
   endpoint after it exists, not on the add-endpoint screen; see
   DEPLOY-BUNNY.md). Do not
   use Override Origin: Magic Containers on a Storage Pull Zone. Leave
   `window.JMODGUARD_API_BASE` unset. Strip Response Cookies must be off
   (Caching → General; `DisableCookies=false`). The `/api*` rule covers
   `/api/legal/style.css`. Add the separate policy rule for `/privacy` and
   `/terms` from the [Bunny edge rule example](DEPLOY-BUNNY.md#5-point-api-paths-on-the-pull-zone-at-the-api-container).

For the initial bootstrap only, upload all six files in the Bunny dashboard (**Browse Files**) with Administration HTML at `/administration/index.html`. After that, GitHub Actions **Publish** builds an independent WebUI package to GHCR on trusted publication builds; it does not upload it to Bunny directly. The owner installs it from **Administration → Updates**, and the API writes it to Storage with `BUNNY_STORAGE_ZONE`, `BUNNY_STORAGE_PASSWORD`, and `BUNNY_STORAGE_ENDPOINT`, then purges the Pull Zone when both `BUNNY_PULL_ZONE_ID` and a scoped `BUNNY_PURGE_API_KEY` (where the Bunny account offers scoped keys; otherwise purge from the dashboard) are set on the API container (never git); see
[DEPLOY-BUNNY.md](DEPLOY-BUNNY.md) and [BUNNY-UPDATES.md](BUNNY-UPDATES.md#storage-zone-publication). A private ops repo is **not required** to install.

**Another host or CDN.** For a fresh install, copy the generated files to the
site root. To upgrade an existing site, package the build from its source
checkout:

```bash
node scripts/package-webui.mjs . "$(git rev-parse HEAD)"
```

Upload the `dist/webui/assets/` tree to `/assets/` before replacing
`index.html` and `administration/index.html` with the files from
`dist/webui/`. Keep the previous assets available while clients can still
have earlier HTML cached or while you may need to roll back. That includes
the legacy root-level scripts, which older pages load as classic scripts.
Configure browsers to revalidate both HTML pages and cache the versioned
assets.

Match the API revision when the page needs new endpoints. If the API is on a
**different** hostname than the pages, set `window.JMODGUARD_API_BASE` to the
API origin in each HTML page before its module script.
Set `JMODGUARD_CORS_ORIGINS` on the API to the page origin. Discord
OAuth still happens on `web.base_url`: for this separate-host setup, set
`JMODGUARD_WEB_BASE_URL` to the same public API origin as `JMODGUARD_API_BASE`
and register that API origin's `/oauth/callback` with Discord. `/login`
and `/oauth/callback` must share that hostname so the CSRF cookies Discord
cannot set are sent back on the redirect. Bunny’s designed shape does not
need that split: the Pull Zone is one hostname for both the files and `/api`.

Proxy `/privacy`, `/terms`, and `/api/legal/style.css` from the public
dashboard origin to the API. Use an exact match for the stylesheet when the
dashboard origin has no API forwarding rule that covers it. Run the
[signed-out policy checks](#public-policy-pages) on the dashboard origin.

Never put a database URL or token in these files.

## Access

`http://localhost:8080` → **Login with Discord** → pick a server. The sidebar
marks servers that are set up and those with enrollment pending. **Your
servers** lists the servers you manage in Discord and shows whether the bot
has joined and dashboard enrollment is complete.

### Enroll a server as a delegated admin

New instances need a Discord account configured as `bot.owner_id` (or
`JMODGUARD_OWNER_ID`) to approve dashboard access for new memberships.
Open **Your servers** and request enrollment for a server where you have
**Manage Server**. Submitting your first server also creates an application for
server admin access, unless you already have a grant. You can see both requests
in **Your servers**. Signing in or opening the page makes no request.

The instance owner or a system admin can review both requests. A server request
can be approved after its applicant has an approved server admin grant. Denying
the admin application also denies the pending server request. A denied applicant
can submit a fresh application. The instance owner can pre-add a server admin
and set their enrollment limit in **Server admins**.
A granted admin only needs approval for the server. The server's **Audit Log**
records requests and decisions. An account can submit up to five new or
replacement server requests per minute.

The admin selects **Invite bot** for an approved installation, then returns
to **Your servers** and selects **Finish enrollment** after the bot joins.
The delegated workspace opens for that server after confirmation. The Discord
application must allow other people to install it through the **Public Bot**
setting. Discord controls which guild permissions the admin can authorize.
If the bot has already joined through a direct Discord invite, the admin can
request approval for that existing installation and finish enrollment without
reinstalling. New bot memberships require dashboard approval regardless of
where the invite came from. Memberships active at upgrade retain their original
Discord permission checks. The configured owner can continue enrolling and viewing
servers without a grant or cap. [Discord bot authorization](https://docs.discord.com/developers/topics/oauth2#bot-authorization-flow)

Select **Remove from system** in **Your servers** to end your server's
dashboard enrollment. This frees its grant slot, if any, and adds an
**Audit Log** entry. The bot stays installed and continues moderation with the
saved configuration. Retained data stays on its existing retention schedule.
Request approval again to restore dashboard enrollment.

The owner can revoke a grant from **Server admins** and remove the bot from
Discord through **Bot servers**. A new grant or a replacement installation
needs new approval. Global configuration and Updates stay owner-only.

### Delegate enrollment approvals

The configured owner can add and remove a **System admin** from the **System
admins** page using a Discord user ID. A system admin opens **Server approvals**
to grant a server admin account or approve or deny pending admin and server requests.
They can also open **Bot servers → Add server** to install the bot in a server
they manage in Discord. Refresh **Bot servers** after Discord confirms the
installation to see the new membership. Dashboard access for that server
still follows the approval flow above. Revoking system admin access removes
the **Bot servers** page and approval controls on the current login.
Previously issued server grants and approvals keep their own lifecycle.

The configured owner alone can manage system admin grants, revoke server
admin grants, change their limits or assignments, remove the bot from servers,
or access Updates, recovery, and global configuration.

**System admins**, **Server admins** and **Server approvals** show each person's
ID, with a name when jModGuard has one: the profile from their last sign-in, or
the name **Bot servers** shows for who added the bot. Anyone else shows as
"Discord user" until they sign in. Names never come from a server's member
directory, because the owner and system admins may not have access to that
server. Grants, approvals and revokes always use the ID.

The bot saves the sign-in username and display name of the people on these lists
in the core database, so the names survive an API restart. A later sign-in
replaces a changed name. The name is deleted when the person's last grant or
pending application ends. Names of other people who sign in are never saved.

### Access by Discord role

In an installation that retains Discord-based access, a Manage Server admin can
let moderators use the WebUI without Manage Server. **Settings → Web UI access
by role** maps Discord roles to a permission level in that server. Roles are picked
by name or by pasted ID or mention, as in the rule editor.

| Level | Includes |
|---|---|
| `dashboard` | Read-only Command Center, Audit Log, Members, Bans, Bot actions and Cases (including evidence downloads). Settings tabs are hidden. |
| `moderator` | Everything in `dashboard`, plus handling [deletion requests](DELETION-REQUESTS.md) for that server. |
| `settings` | Everything in `moderator`, plus edits to automod rules, badwords, known spam, known-bad images, templates, log channels and filters, and bot settings for that server. Commands are visible but read-only. |

Manage Server stays required for commands (a command plan can grant roles and run
bans, kicks and timeouts through the bot, and a command's allowed roles change who
can run it), copying configuration, member import controls
(Pause, Resume, Retry, **Reconcile from Discord**), case notes and the role list
itself. Case removal, the Removed records view and case-removal roles stay with
Administrators and the server owner. Global configuration, Administration (Updates),
the Owner sections (including Bot Resources, Database Usage and Platform analytics) and **View as…**
stay with the configured bot owner. Ban, unban and ban-reason edits keep
their own Discord **Ban Members** requirement.

Deletion requests need a moderator of that server: the server owner, or a
Discord permission of Administrator, Manage Server, Kick Members, Ban Members,
Manage Messages or Timeout Members, or a role mapped to `moderator` or
`settings`. A Discord moderation permission without a mapped role opens only
the deletion requests for that server, not the rest of the dashboard. `/api/me`
marks each listed server with `can_handle_deletions` and lists such a server
with `access: "none"`; the WebUI then opens it on **Deletions**. The deletion list returns
the page's membership token, which its other reads and writes then present.
The API checks this with the same fresh Discord data as other routes, and the
bot checks it again from its own member data before it records, verifies,
confirms, retries or cancels a request. **View as…** can read deletion requests
but never change them.

The API checks the user's current roles with Discord
(`guilds.members.read`, `GET /users/@me/guilds/{id}/member` with the user's own
OAuth token) and reuses an answer for at most 4 minutes. When the bot sees that
member's roles change, a server role's permissions change or the role is deleted, or the server owner change, it records that in the
database and the next request asks Discord again, so a removed role usually stops
working within a few seconds and always within 4 minutes. If Discord cannot confirm the roles, the request is
refused. Accounts that signed in before this scope was requested must sign out
and sign in again before role access works. The bot rechecks the actor's roles
from its own Discord data before applying a settings edit or a log-channel
change. Hidden controls are presentation only; the API refuses every request the
level does not include (`403` `guild_access_denied`). Role list changes are
written to the API log with the acting user. Server discovery has a five-second
budget for role checks. If a dependency fails or that budget expires, or Discord
refuses a new server list and the last one is more than 5 minutes old, the WebUI
marks the server list incomplete; it does not grant access to any unverified
server. A rate limit alone does not count while the list is current, and neither
does a server whose data the bot has not set up yet. The help icon names each
server, check and reason, and the API log has the cause once per new failure
(`server access check could not finish`). A visible page checks again on its
own, after 5 seconds at first, then up to 3 minutes apart, and waits out a
Discord rate limit; **Retry server discovery** checks at once. The open page and
unsaved edits stay. Successful role reads are cached in a
bounded 10,000-entry cache. Unsaved role-mapping edits survive other Settings saves.
The **Members** tab searches saved member IDs and names without a browser-side
Discord roster request. It shows current status, known join dates, linked
moderation cases and the [durable import state](MEMBERS.md). All its reads
require the loaded page's enrollment token. A read-only preview can inspect
the directory but cannot request Pause, Resume, Retry or **Reconcile from Discord**.

## Workspace and saved changes

Use the server icons to switch servers. A green dot means enrollment is complete.
**Expand server rail** shows names, labels pending enrollments and keeps the
rail open across pages and reloads. When you turn
off **Keep open**, the rail stays open in this browser tab until you change
workspace pages or reload. Switching servers on the same page keeps it open.
Other browser tabs return to icons as soon as you unpin the rail.
**Collapse server rail** returns to icons immediately.

At the end of the rail, the monitor, sun and moon buttons set **Appearance** to
System, Light or Dark. Select your account card to **Sign out**. Bot owners also have **Administration** and, for
servers they manage, a profile picker and **View as…**. In a preview, use
**Exit preview** there. On narrow screens, you can scroll the server icons
sideways while the rail controls stay in view. Open **Fleet & Access** from
the top navigation.

**Command Center** is the default page. Switching to an enrolled server opens
its Command Center if you have dashboard access. On a server page, clicking
the active server again keeps your page and unsaved edits. From **Fleet &
Access** or an owner page, clicking that server returns to its Command Center.

Bookmarks and saved sections for either `dashboard` or `analytics` open the
same view. Bot owners can also open **Platform analytics**, **Bot Resources**
and **Database Usage** from the Command Center tabs.

Use **Configuration** for automod rules, spam lists, commands, templates, log
channels and settings. **Records** includes the Audit Log, Bans, Members,
Bot actions, Cases and Deletions. These pages and those in **Fleet & Access** keep
Refresh in the header and their notes in a **Good to know** card below the table.
Navigation shows only the pages you can access. On small screens the navigation bar and tables scroll horizontally.

The **Server setup** bar links to the steps still needed for the selected
server. If a log channel change is pending, open **Log Channels** to check
its result.

On **Your servers**, use **Go to** to focus the selected server’s request,
invitation or finish button. The jump clears a search that hides the server.
Activate the button there to continue. While you wait for approval, **Show
server** takes you to the entry.

Rule badges distinguish enforcement state from global defaults and server overrides.
Every automod rule editor uses one layout ([#621](https://github.com/jatmn/jModGuard/issues/621)):
Enabled and Dry-run toggles in the header, a one-line summary that updates as you edit
(for example "When someone sends more than 5 @everyone, @here or role mentions within
10 seconds: Ban (keep messages). Dry-run: only logs."), then **Trigger**, **Actions**,
**Exceptions** and **Scope** (the channel filter) sections. For the bot owner, built-in
rules end with a red **Administrator** box whose **Applies to** saves the rule for this
server or globally. Everyone else saves for this server, and **View as** previews, which
are read-only, don't show the box. The command editor ends with the same box for custom
commands. Custom rules keep their log and case options under
Actions. Only Trigger differs between rules; its inputs read as one short sentence.
Escalation steps are compact rows that show only the chosen action's own setting: minutes for a timeout, the message choice
for a ban. Save, Reset and Cancel stay visible while the editor scrolls.
**Badwords**, **Known spam** and **Known-bad images** share one layout: the automod rule behind the
list and a **Good to know** card, with the add form and the list beside them. The rule card matches
**Automod Rules**: source badge, **Off** / **Dry** / **Live** control, steps and exemptions. It also names
the trigger and says when the rule is off, in dry-run or inactive. **Edit actions & exemptions** opens
the rule's editor. On narrow screens the cards stack.
Exception and channel pickers show names: roles and channels come from the bot's
latest snapshot of the server (`guild_server_names`, refreshed on Gateway connect and
on every role or channel change), users from the Members directory search. Each choice
is a removable chip; the saved rule still stores decimal ID strings. A channel in both
**Skip channels** and **Only check these channels** turns red in both lists. The editor and
the API refuse to save the rule, also from its Dry and Live buttons, until the
channel is removed from one list. **Off** still stops a rule stored that way. Role and channel
choices use native selects (channels grouped by category; `@everyone` is not offered).
Before the bot's first snapshot, for global rules, or if names fail to load, the pickers
take pasted IDs, mentions or links instead. Commands keep
names separate from their scope badges. Template cards pair a full-width editor with
a preview, with **Save** and **Reset to global** (asks first) below. For the bot owner, each card also
has a red **Administrator** box whose **Save to** saves the template for this server or
globally; a global save leaves a server's own template in use. Everyone else saves for
this server, and **View as** previews are read-only. Log-channel cards separate
the destination from per-event ignore lists; each section keeps its own save action.
**All streams** keeps the ignore lists closed and shows how many entries each has. Choose
one event to open its lists. The event list names each destination, or shows
the ID when the bot no longer sees that channel.
These layouts adapt to narrow screens and use the selected light or dark theme.

The selected server and section are remembered in this browser for each signed-in
account and API origin. Restored server IDs are checked against your current
manageable-server list. If a server is no longer available, the first accessible
server is selected. Browser storage is optional; if blocked, the app still works,
but selection will not survive a reload. Settings themselves always come from the
API and are never restored from browser storage.

The Audit Log, Bans and owner Bot servers lists keep
their last usable response in memory and in this tab's `sessionStorage`, per
signed-in account and API origin. Guild copies also match the loaded bot
enrollment. Lists match the filters, cursor and selected page size. When a copy
is available, returning to the page or reloading shows it at once. The page
shows **Refreshing…** during revalidation and **Last updated** with the time of
the last good response. On a temporary failure, the copy stays on screen with
a stale notice. If guild access is denied or cannot be verified, the page
discards the cached data. Tab storage for display copies is limited and yields
space to save and moderation request identities. Large responses can still be
kept in memory.

Automatic revalidation runs on visible pages, about every 3 minutes after a
read completes. Returning to a hidden tab starts a refresh if one is due.
Automatic list loads pause between requests while hidden. **Refresh** asks
the API, which can reuse a fresh Discord snapshot and can call Discord when
its refresh or authorization rules require it. Signing out, losing the session
and View as… previews do not use or keep these copies. Settings, bot-action
receipts and other pages are not cached.

Use **Save** in an editor to apply changes. While an action is running, controls
are disabled to prevent duplicate saves or switching its target server. If a
configuration refresh fails, the workspace shows **Retry** instead of stale
settings. Server loads ignore out-of-order responses. Navigation warns before
discarding unsaved edits, including action/step additions and removals. Ordinary
settings, rule, badword and template saves apply the authoritative
representation returned by that mutation instead of downloading the complete
configuration bundle again. Multi-section copies and responses without a
representation still reload the authoritative snapshot. Command saves always
reload it: built-in override aliases resolve against the other commands, so
one save can change another command's aliases. Other edited fields stay
marked **Unsaved changes**, including when a field-specific settings action runs or
a failed refresh needs Retry. Log-channel saves immediately show the accepted queued
value, clear the submitted row's dirty state, and reconcile the terminal bot-action
receipt automatically; the queued badge does not claim bot validation has completed.
Drafts remain in memory only and are discarded when
you confirm leaving the workspace.

A Global rule save writes the global rule and clears the current server's override
in one transaction. Retrying an unresolved save retrieves its acknowledgement;
the workspace then refreshes current configuration. If that refresh fails, use
**Retry**. Closing the editor does not undo an acknowledged global write.

## Tabs

| Tab | What it does |
|---|---|
| **Command Center** | activity and membership trends for one range (7, 30 or 90 days, one selector for every panel): a compact KPI strip (member directory size with a partial/unverified badge, net growth, joins, leaves, warnings, bans, spam hits, mod actions, timeouts), each with its change against the previous period of the same length and a daily sparkline; aligned daily enforcement bars; joins/leaves with a running net-change line; top automod rules, mod actions by type and by moderator (names from the stored member directory); and a weekday × UTC hour heat map. Hover or arrow keys show exact per-day values. One captured membership-bound summary read per range, served from stored records only; the API caches complete answers for 30 seconds per membership and range and the browser reuses loaded ranges for 60 seconds |
| **Automod Rules** | per-rule editor: trigger settings, action escalation table, whitelists, dry-run, scope, reset-to-global (asks first). The selected rule's **Changes** view compares its settings with the global defaults, naming roles, channels and users |
| **Badwords** | add/remove regex patterns (server; global if bot owner), live tester; invalid legacy patterns show **not enforced** |
| **Commands** | list with a per-server on/off switch and source badges. The selected command's **Summary** shows its steps or settings, who can use it and where; **Changes** compares each setting with the shipped default or the global command. **Reset to default** and **Reset to global** ask first, then discard the server's own version. A global command without a server version shows only its state here; only the bot owner can turn it on or off for every server or delete it, in the red **Administrator** box. Form editor with a live summary (Basics, What it does, Who can use it and where, Logging): typed behavior settings, role/channel name pickers, a log event dropdown; **Also allow these roles** lets members with a chosen server role use a `mod` or `admin` command without that permission (Manage Server only; per server, not in the global scope; see [Commands](COMMANDS.md#permission-levels)); custom commands use the **step editor** (one compact row per step); built-ins take per-server overrides (name and behavior kind fixed, permission never below the shipped level); delete custom commands; the bot owner sees a collapsed read-only raw behavior view |
| **Templates** | edit event templates with live preview; server or (owner) global scope |
| **Log Channels** | map each event type to a channel in that server, chosen by name or pasted as an ID, `<#id>` mention or Discord channel URL; queued for the bot; save the members, bots and source channels each event ignores |
| **Audit Log** | retained event history (type, user, actor), including older routine rows. New routine events report to Discord channels. It uses the same filter bar as Cases and Bans: event type, **User** and **Actor** (a name or ID; names come from the member directory), **Search** (reasons, rule and command names, IDs, event names and directory names), and a UTC date range, with filter chips and **Clear filters**. Users and actors show a letter avatar, their directory name and `@username` when known, and their ID as a copyable chip; select a name to filter by that person. **Details** is a readable summary for each event type, such as "Banned: Reason unavailable · via Discord" or "Timed out until 11/14, 4:05 AM", without internal fields. Automod events name the rule's action, because they do not store whether it worked; check Cases for a recorded result. `!timeout` command events say the timeout changed, because they do not store whether it was added or removed. Events that name a ban row offer **View ban**, which opens Bans filtered to that user. Events do not store case IDs, so they do not link to Cases. The bot owner also gets a collapsed **Raw** toggle with the stored JSON, which is the only view for an unknown event type. Select **Time**, **Event**, **User**, or **Actor** to sort the whole log (people sort by ID), and select the heading again to reverse it. Time starts newest first. Use **Rows per page** and **Next page** to browse more matches. The browser remembers the page size and the URL preserves the size, sort and applied filters |
| **Members** | the member import status in its own card, then the saved directory: each member's name, copyable ID, relative and exact join time and a status badge with the current ban reason. Search the directory and filter by status or join dates. Select **Member**, **User ID**, **Joined**, or **Status** to sort the whole list and select the same heading again to reverse the order. The default is newest join first, and the URL saves the sort and filters. Open a member’s history to see linked cases. Request Pause, Resume, Retry or **Reconcile from Discord** when permitted |
| **Bans** | recorded bot and observed Discord bans. Each person shows a letter avatar, bold display name, muted `@username` and their ID as a small copyable chip; names the row lacks come from the member directory. An automod ban's moderator reads "jModGuard (automod: rule)"; a ban recorded with both a moderator and an automod rule shows the moderator with that label beneath, and a missing moderator reads "Unknown". The reason is clamped to two lines and expands on click, a missing reason is a muted placeholder, status is a Banned/Unbanned badge and the time is relative with the exact time below it. **Ban user** opens a dialog (member search or a pasted ID, reason, message-deletion window of 0, 1, 3 or 7 days, optional minutes until an automatic unban) and queues a real Discord ban for the bot; the dialog follows its receipt for up to a minute and shows the result or refusal, which Bot actions keeps. An edit icon replaces the jModGuard reason inline: Discord keeps the reason it was given, the row keeps showing the original, and each edit is an Audit log `ban_reason_edit` event (who, when, previous and new reason). When the ban row is linked to a case (the operation ID saved on the row, as for bot, automod and Bans-page bans, or the Discord audit entry its ban event recorded, as for bans made in Discord), the edit is also added to that case's history as a reason correction with the same facts; the case keeps its original reason. Each committed linked edit retains its exact source, membership and audit-event identity until its history append is acknowledged. The bot retries pending appends in bounded maintenance batches after a transient store failure, even after another edit, without rewriting the current reason; a retry or lost acknowledgment adds no second entry. A ban with no such link, such as a `!ban` command row, or whose case was removed, keeps only the Audit log event. Unban is queued for the bot and its confirmation names the user |
| **Cases** | filter by action, outcome, subject and moderator. People show as in Bans, with names from the stored member directory; select a row to open its case file in a dialog: header badges, who (subject and moderator or automod, with links to their Members page and other cases), why, a readable timeline, evidence as message cards with image previews and downloads, and Add note / Remove case record (removal never undoes Discord) |
| **Deletions** | moderators of the server record, verify, preview, confirm and retry [deletion requests](DELETION-REQUESTS.md), and copy a private result for the requester. Shown to the server owner, Discord moderators (Kick, Ban, Manage Messages, Timeout Members, Manage Server or Administrator) and `moderator` or `settings` roles; a moderation permission alone shows only this tab. **Deletions (all servers)** is the bot owner's private version across every hosted server |
| **Bot actions** | the latest 50 ban, unban, log-channel, member-import and leave requests: the action, its target, who asked (names from the member directory, IDs as copyable chips), the status and a readable result; cancel unstarted work; force-cancel a stuck log-channel request so a new save can run (does not undo Discord) |
| **Settings** | prefix (**Use global**, or clearing the field and saving, asks first), bot nickname (persisted immediately, then asynchronously applied/cleared on Discord by the bot; transient failures use persisted bounded backoff and permanent failures are shown for operator action; empty / `!setname` with no args / `/setname` without `name` all clear); delegated case-removal roles, picked by name; **copy config from another server**; Web UI access by role; for the bot owner, a red **Administrator** box at the end with the global prefix. Role edits open once the saved roles have loaded. Short cards sit side by side and stack on narrow screens or with enlarged text |

In the **Server access** sidebar group, **Bot servers** lists the bot's servers
for the configured owner and system admins. The **Owner** group appears only
for the configured owner and needs no selected server. **Server admins** shows
each Discord account with a grant, its pending and approved servers, and its
enrollment limit. Each assignment uses one slot until the owner revokes it.
Set the limit to a nonnegative whole number. A limit of zero pauses new
requests. Changing the limit keeps current assignments in place.
The configured owner's own enrollment is unlimited. Revoke an individual
server assignment to free a slot, or revoke the grant to remove all of the
account's delegated access. Both actions leave the bot and its data in the
server. A fresh approval can restore access to the current bot membership.
**Bot Resources**, **Database Usage**, **Platform analytics** and
**Deletions (all servers)** are also
available in this group. Database Usage shows one card per physical database (core and
each guild store): a health badge from its operating state (OK, Pressure, Capture paused,
Growth stopped, Writes paused, Stale or Unknown), allocated size, share of the 1,000 MB
limit and distance to the next threshold, a 0–1,000 MB bar with the 700/800/900/1,000 MB
marks, used against reusable pages, each guild store's snapshot footprint against its
budget, and one freshness chip. **Trend** shows the last 60 successful overview
measurements for that database since the API started. After two readings, the
line follows the elapsed time between measurements and scales to the lowest
and highest recorded sizes. The capacity bar above shows the full limit.
Open **Details** for remaining space, capture and cleanup status, the age of
the bot heartbeat at the last check, and **Show current breakdown**. Refreshes
keep the drawer and its breakdown open.
The breakdown shows its own sample age because its figures can be older than
the current totals. An unknown allocation is
drawn as an empty dashed bar, never as free capacity; a failed refresh keeps the last
figures marked stale. See [database capacity](DATABASE-CAPACITY.md). Platform analytics
is the fleet view for a 7, 30 or 90-day range: fleet totals with the change from the
previous range and daily sparklines, every enforcement metric and fleet membership per day
at once, the most and least active servers, the biggest movers, each server's share of
bans, spam hits and mod actions, and a sortable, filterable server table with names, icons,
per-metric share bars and member directory status (importing, unverified or unavailable).
The charts load independently of current directory totals. Changing the range reuses
those totals while the page is open. If the charts and member totals cover different
servers, the dashboard shows a warning and identifies servers outside the member snapshot. **Refresh**
reloads both. With an older API that only supports the combined read, the dashboard
uses that response until the page is reopened.

**Bot Resources** is the system status view for the bot and API processes over a
1-hour, 24-hour, 7-day or 30-day range (`GET` or `POST /api/owner/resources?range=`,
owner only, others get 401 or 403). The bot and API cards show CPU as a percentage of one core, matching
`!status`. Usage can exceed 100%. Each CPU chart scales to its own range, with
the CPU limit and schedulable CPUs listed separately. The cards show memory
in MiB against its limit, whether the reading includes page cache, and the
range peak. Disk usage includes measured temporary and log directories.
Database size is on **Database Usage**. Process details include version, commit,
uptime, last restart, restarts in the range, pod and region.

When configured, **Bunny cost estimates** shows accrued and projected USD by
service for the UTC billing month, with up to 12 past months of stored
estimates. The Magic Containers projection comes from Bunny's monthly summary.
Its partial estimates cover CPU, RAM, egress, and allocated volumes when
available. The CPU detail shows estimated average cores per pod for the latest
closed hour, converted from the reported percentage of the standard allocation.
The history shows a subtotal of known estimates, marks partial service costs,
and keeps missing values separate from $0. After a configured resource ID
changes, each service keeps one history series. Past months include the
estimates saved for the earlier resource, and **resource changed** marks the
last month that has them. The current month shows only the configured
resource. A configured CDN pull zone adds
month-to-date usage. Confirm Standard Network pricing to include its lower-bound
cost estimate. The owner page reads snapshots and keeps the most recent
same-month figures and timestamp during a provider outage.
See [Bunny provider configuration](CONFIGURATION.md#bunny-provider-cost-estimates).

Below are bot activity (Gateway events per minute and by type, logical Discord REST requests,
429s and rate-limit waits by bucket, shard latency, writer-lease generation and margin,
guilds, capture queue), API activity (requests per minute, p50/p95 latency, 4xx/5xx,
active sessions, OAuth and Discord 429s, and the API's Discord requests and 429s by
OAuth route) and cost drivers per minute (database round
trips, read and write transactions, primary-routed statements, Discord requests, log
output, API response bytes).
Primary-routed statements count every statement a process sends in a transaction the
provider routes to the primary (all but `BEGIN READONLY`), including that `BEGIN` and its
`COMMIT` or `ROLLBACK`, plus the bot's writer-lease renewals. Core and guild-store databases are
totalled apart. **Cost drivers** shows per-minute averages and total primary `BEGIN`
timeouts for each process. Expand **Primary statements by code path and BEGIN latency**
to see statements ranked by the code location that opened the transaction
(for example `db/moderation:<line>`, prefixed `guild ` for a guild store) and core
`BEGIN` latency buckets in ascending threshold order. No SQL text or identifiers are recorded. A
prepared query counts once. Each stored minute and hour keeps its 24 busiest labels per
family and process, ranked by count rather than arrival; the rest count as `other`. The
1-hour and 24-hour ranges rank across every saved minute. The 7-day and 30-day ranges read
hour rows. Once an hour ends, its labels are ranked again on the sum of all its saved
minutes; only the current hour ranks by its running totals. These totals cover only the
bot and API processes. Each launcher
(`jmodguard-updater`) also sends primary work that is not shown: its launcher fence renewal
every 5 seconds (one statement, about 720 an hour) and its update-control reads. Add that
separately before comparing the core total with the provider's primary-forwarded queries.
Each logical Discord request counts once, including direct bot log deliveries. Internal
rate-limit retries share the original request count.
The database client does not report rows read.
The API's values are
live (5-second samples); the bot saves its status and both processes' history once a
minute (the API's minutes reach it over the private read link). Both cards
show **Stale** when the sample age, including time since the response, exceeds
the longer reported freshness window (normally 2 minutes and 5 seconds).
Fresh cards show **Ready** or **Not ready**. Missing samples show **Unavailable**
and leave gaps in charts. History reads are cached for 20 seconds. See [Bot Resources rollups](DATABASE-BASELINE.md#bot-resources-rollups).

**Reading API activity.** Health and readiness checks are excluded. A saved
interval with no counted requests contributes zero requests per minute and
has no latency point. If requests resume after a restart, the latency chart
can show just a short trace at the end even while the bot has handled Gateway
events throughout the range. A gap in the request line means the interval has
no saved samples. Rates use only the minutes recorded. Positive API rates below
0.01 requests per minute display as `<0.01`.

The bot collects completed API minutes over the private read link, requesting
minutes newer than its last successful save. Each new minute and its hourly
totals commit together. Restarts and deploys using the same database preserve
minute rows for 48 hours and hour rows for 31 days. The API keeps only the last
30 completed minutes in memory for retries. A restart of the API loses the
open minute and any completed minutes the bot has yet to collect. A longer
collection outage can also leave gaps.

The p50 and p95 tiles and p95 chart show inclusive upper bounds on recorded
time to response headers. For example, 501 ms falls in the `<= 1,000 ms` bucket
and 1,001 ms in the `<= 2,500 ms` bucket. A percentile above 30,000 ms has no
finite bound and is unavailable. New samples round up to whole milliseconds.
Older samples truncated fractional milliseconds before bucketing.

The retired general message/member activity archive and chat-retention controls remain
removed. Saved Members selections reopen the bounded directory described above.
Publish matching API/frontend versions; older pages submitting
retention settings must reload. See [logging/data behavior](LOGGING-DATA.md).

## Global vs per-server config

Rules, badwords, commands, and templates are stored either
at **server** scope or **global** scope:

- global values act as defaults for all servers;
- a server value overrides the global one;
- editors show which scope applies ("server override" / "global" badges).

**Log channels are always per-server.** Discord channel IDs belong to one
server, so they cannot be global defaults or copied between servers. The
page has no scope choice, and the API refuses a global log channel, also from
the bot owner. The Log Channels tab accepts a raw snowflake, `<#id>` mention, or channel URL
as a **string** (never a JavaScript `Number`). The same snowflake parsing
applies to role/user/channel ID fields on Rules, Commands, and Settings.

**Global writes are owner-only.** The API requires the signed-in Discord user
to match `bot.owner_id` (non-zero) for:

- path `guild_id=0` (e.g. global prefix via `PUT /api/guilds/0/settings`);
- request body `"scope": "global"`;
- deleting a global badword row.

`/api/me` includes `is_bot_owner` and `preview` when this
tab is a read-only permission preview. The SPA hides Global scope controls and the
global-prefix card when that flag is false. Guild admins still see global
badwords (read-only) because the bot enforces them. Badword list entries include
`valid` / `error` — patterns that fail compile limits are shown as **not enforced**.

The configured bot owner can open **View as…** for a guild they can manage. That new
tab sends `x-jmodguard-preview` and shows **Preview — changes disabled**. The original
owner tab keeps write access. The bearer is handed to the new tab in a URL fragment
(not a query parameter), remains there as a reload-safe tab marker until explicit exit,
and expires after one hour. Administrator, Moderator, and
Member apply distinct synthetic permission masks to permission-dependent responses;
the owner's live Manage Server permission is still rechecked before every guild read.
Preview never makes `is_bot_owner` true.
The same-origin **Administration** link appears whenever `/api/me` identifies the bot owner. It opens `/administration/index.html` (Updates) and uses the existing session.

The **Settings → Copy configuration from another server** action copies any
subset (everything / rules / badwords / commands / templates / settings) from
one of your other servers into the current one — one-click carry-over between
servers. Log channels are intentionally excluded because their Discord channel
IDs are server-specific. You must have Manage Server on the source guild.

Badwords copy is **validate-then-replace**: the destination is replaced with
the enforceable subset of source patterns. Invalid source patterns are counted
as `skipped_badwords`. If the source has patterns but **none** are enforceable,
the copy is **refused** (HTTP error) and the destination is left unchanged —
including when copying “everything” (the whole transaction rolls back).
Empty source clears destination badwords (intentional empty replace).

## API

The UI talks to a JSON API under `/api/...`; every guild endpoint checks the
session can manage that guild (or bot ownership for global scope):

```
GET    /api/me                         # includes is_bot_owner, preview
POST   /api/me                         # same body as GET; SPA login bootstrap (not CDN-cached)
POST   /api/preview                    # owner-only; returns a tab-scoped preview token
DELETE /api/preview                    # exit preview; owner session is unchanged
GET    /api/guilds/{id}/config
POST   /api/guilds/{id}/config         # same body as GET; SPA workspace load (not CDN-cached)
PUT    /api/guilds/{id}/settings
GET    /api/guilds/{id}/rules/{rule}          PUT/DELETE …
GET    /api/guilds/{id}/server-names   # settings level: bot's latest role/channel names
POST   /api/guilds/{id}/server-names   # same body as GET; SPA rule editor pickers and exemption names
POST   /api/guilds/{id}/members/names  # dashboard level; up to 25 string user_ids, returns ID-to-display-name map
GET    /api/guilds/{id}/badwords              POST (add) / DELETE /{word_id}
GET    /api/guilds/{id}/commands              POST (create) / PUT|DELETE /{name}
GET    /api/guilds/{id}/templates/{event}     PUT/DELETE …
GET    /api/guilds/{id}/logchannels/{event}   PUT/DELETE …
POST   /api/guilds/{id}/logchannels/{event}   # same body as GET; SPA receipt read
POST   /api/guilds/{id}/copy
POST   /api/guilds/{id}/testregex      # pattern/sample length + compile limits
GET    /api/guilds/{id}/events?event=&user=&limit=
POST   /api/guilds/{id}/events         # same query as GET; SPA audit log
GET    /api/guilds/{id}/bans
POST   /api/guilds/{id}/bans           # same query as GET; SPA bans list ({bans, names})
PUT    /api/guilds/{id}/bans/{ban_id}/reason  # Ban Members; jModGuard reason only, never Discord
POST   /api/guilds/{id}/ban            # Ban Members; queued real Discord ban
POST   /api/guilds/{id}/unban
GET    /api/guilds/{id}/stats          # guild-scoped aggregates only
POST   /api/guilds/{id}/stats          # same body as GET
GET    /api/guilds/{id}/analytics      # ?days=7|30|90 (default 30): every Command Center panel + member directory size
POST   /api/guilds/{id}/analytics      # same body as GET; SPA Command Center
POST   /api/platform/analytics         # owner-only, ?days=7|30|90 (default 30): fleet trends, previous-range totals, per-server rows, member directory totals
                                       # include_members=false omits the directory totals and skips all guild-store reads
POST   /api/platform/analytics/members # owner-only current member directory totals, coverage, and captured guild IDs
GET    /api/guilds/{id}/actions
POST   /api/guilds/{id}/actions        # same body as GET; SPA bot actions
GET    /api/guilds/{id}/cases          # query options below
POST   /api/guilds/{id}/cases          # same query as GET; SPA case list
GET    /api/guilds/{id}/cases/{case}
POST   /api/guilds/{id}/cases/{case}   # same body as GET
GET    /api/guilds/{id}/cases/{case}/evidence
POST   /api/guilds/{id}/cases/{case}/evidence  # same body as GET
GET    /api/guilds/{id}/cases/{case}/history   # POST on this path adds a note
GET    /api/guilds/{id}/case-delete-roles
POST   /api/guilds/{id}/case-delete-roles  # same body as GET
PUT    /api/guilds/{id}/case-delete-roles
GET    /api/guilds/{id}/access-roles       # Manage Server only
POST   /api/guilds/{id}/access-roles       # same options and body as GET
PUT    /api/guilds/{id}/access-roles       # {roles:[{role_id,level}], revision}
POST   /api/guilds/{id}/deletions          # moderator: this server's requests and retention
POST   /api/guilds/{id}/deletions/{req}    # moderator: one request (read)
PUT    /api/guilds/{id}/deletions/{req}    # moderator: record {subject_id}; req is a browser-chosen 32-hex ID
DELETE /api/guilds/{id}/deletions/{req}    # moderator: cancel before confirmation
POST   /api/guilds/{id}/deletions/{req}/verify   # {method: discord_dm|server_message|signed_in_ticket|other_channel}
POST   /api/guilds/{id}/deletions/{req}/preview  # read; verified requests only
POST   /api/guilds/{id}/deletions/{req}/confirm  # queue the erasure
POST   /api/guilds/{id}/deletions/{req}/retry    # resume a request that needs attention
POST   /api/owner/deletions                # owner-only: operator requests across hosted servers
PUT    /api/owner/deletions/{req}          # owner-only: record in every hosted server; same steps below it
                                       # owner confirm body: {guilds:[previewed ids], subject_id: previewed account}
```

Settings reads both role cards with `POST /api/guilds/{id}/access-roles?include_case_delete_roles=true`.
The opt-in `case_delete_roles` array shares the access-role read's enrollment and revision.
It contains role IDs for callers who also have Administrator permission or own that server,
and is empty for other Manage Server callers. The two role saves still use their respective PUT routes.

Scopes in request bodies: `"scope": "guild" | "global"` (`global` requires
bot owner).

### Cases list

The GET and POST list routes accept the same query parameters.

| Parameter | Behavior |
|---|---|
| `sort` | `date` (by action time), `case` (case ID), `action`, `subject` (numeric ID), `actor` (numeric ID), or `outcome`. Case ID breaks ties. If only `dir` is supplied, the sort is `date`. |
| `dir` | `desc` or `asc`. If only `sort` is supplied, the direction is `desc`. |
| `action`, `outcome` (alias `status`), `subject`, `actor` | Exact filters. Subject and actor take decimal Discord IDs. |
| `q` | Up to 200 characters of literal substring search over reason, case ID, action, outcome, subject ID and actor ID, with ASCII case folding. |
| `from`, `to` | Inclusive UTC calendar dates in `YYYY-MM-DD` format. Either bound may be omitted. |
| `limit` | Page size, default 50 and clamped to 1–100. |
| `after` | Omit for the first page. Pass the previous page's opaque `next_cursor` unchanged. For live lists, keep the same guild, filters, sort and direction. A mismatch returns HTTP 400. |
| `removed` | `true` lists IDs for cleanup in ascending order and requires Administrator permission. Use only `limit` and `after` with this mode. |

The response includes `cases` (ordered IDs), `summaries` (keyed by case ID),
`names`, `can_delete` and `next_cursor`. A null `next_cursor` means there are
no more rows. When both `sort` and `dir` are omitted, the first page uses
ascending case ID order. Legacy live clients can continue in that order by
passing the last visible case ID as `after`. They can also use the returned
opaque cursor with the same parameters. The dashboard requests `sort=date&dir=desc`
by default.

The list reads current case outcomes. An outcome that settles between requests
can move a case across the cursor when sorting by outcome.

## Auth & sessions

- Discord OAuth2 uses the scopes `identify guilds guilds.members.read`. The
  API stores the Discord user ID, OAuth access token, and refresh token
  (when issued) in a server-side session in memory keyed by the
  `jmodguard_session` cookie. The API uses the session to look up servers and check permissions.
  Signing out clears the session. After 7 days of inactivity a session
  expires and can no longer be used. Expired records can remain in the API
  process’s memory until a restart clears all sessions.
- OAuth CSRF is a host-only cookie compared to Discord's echoed `state`
  (empty or mismatched state is rejected). Successful login rotates the
  session id.
- Session cookies use the `Secure` flag when `web.base_url` starts with
  `https://`. API JSON sets `Cache-Control: private, no-store`,
  `CDN-Cache-Control: no-store`, and `Vary: Cookie`. The page loads the
  signed-in workspace with `POST /api/me` so a CDN cannot reuse a cached
  `GET /api/me` identity after the in-memory session is gone. Guild settings
  load with `POST /api/guilds/{id}/config` for the same reason. Log-channel
  receipt checks and the Bot actions table use `POST /api/guilds/{id}/actions`.
  A failed log-channel receipt reads
  `POST /api/guilds/{id}/logchannels/{event}`. Rules, badwords, commands,
  templates, and the Settings tab already render from that POST config
  document. Command Center trends, the audit log, bans, case lists, a case,
  and its evidence list also use POST. Case history stays GET because
  POST on that path adds a note. Evidence file download stays GET. Expose
  publicly only behind HTTPS (see SETUP.md §8). On Bunny, API-path edge
  rules must Override Cache Time = 0 in addition to Bypass Perma-Cache;
  see [DEPLOY-BUNNY.md](DEPLOY-BUNNY.md).

### Known-bad images

Known-bad images are managed per server under **Known-bad images**. Search by
hash or note; add a confirmed SHA-256 digest and optional safe label, or remove it.
Saves require Manage Server permission (or a `settings` access role) and an
online bot writer. See
[exact-image detection](IMAGE-SPAM.md#known-bad-image-management) for first-post
matching, dry-run/enforcement behavior and hash-only retention.

### Appearance

Choose Light, Dark, or System from the Appearance selector on the sign-in screen or the icon buttons in the server rail. Light uses a pale blue workspace. Dark uses layered slate surfaces and muted dividers. Blue highlights keyboard focus, selections, and primary actions. The browser remembers this preference across reloads and sign-ins. System follows your device appearance, including changes while the page is open. If browser storage is unavailable, the choice still applies for the current page. Mantine components use the same panel, text, border, and blue accent tokens as the workspace.

### Icons

The Web UI draws every icon as an SVG from one shared set in `frontend/icons.js`; it never
uses emoji or text glyphs as icons. The paths are hand-authored for this project, so the set adds
no icon-library dependency or third-party source. Discord template previews still show what the
bot will post, including any emoji in the template.

Each meaning has one icon and one fixed color, the same on every page and in both themes:

| Action | Icon | Color |
|---|---|---|
| Ban, Bans menu | hammer | red |
| Remove or delete | trash | red |
| Remove the bot from a server | leave (door with arrow) | red |
| Unban | person with a check mark (never a padlock) | green |
| Edit | pencil | blue |
| View, open a case or history | eye | blue |
| Download evidence, retry cleanup | download, circular arrow | blue |
| Copy ID | copy | gray |
| Cancel a queued bot action | circled x | gray |

Row and record actions on report pages are compact 24px icon buttons. Each keeps its name as
its accessible label and hover tooltip, its confirmation dialog, and the shared busy/disabled
state. Form-footer buttons such as **Save** keep their text. Navigation and Administration
icons appear beside their labels, including a purple bar chart for Command Center and teal people
for Members. Sidebar icons sit on small tiles to stay readable on the highlighted item and
keep their labels for screen readers when collapsed. The server rail uses the same icon set for
**Administration** (crown, blue), **View as…** (eye, blue), **Exit preview** (back arrow,
gray) and **Sign out** (door with arrow, gray). Its **Appearance** buttons (monitor, sun,
moon) use the text color and highlight the current choice.

Icon colors are their own `--icon-*` palette in `frontend/style.css`, separate from the theme's
primary and accent colors. Light and Dark use a lighter or darker shade of the same color, and
every shade keeps at least 3:1 contrast against the surfaces icons appear on.
