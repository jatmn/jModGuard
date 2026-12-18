# jModGuard

[![CI](https://github.com/jatmn/jModGuard/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/jatmn/jModGuard/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/jatmn/jModGuard)](https://github.com/jatmn/jModGuard/releases/latest)

jModGuard is a Discord moderation bot for server admins and mod teams, designed to run on Bunny.net. Give moderators familiar commands in chat, catch spam automatically, and manage settings and review cases from one WebUI across your servers.

[Deploy on Bunny.net](docs/DEPLOY-BUNNY.md) · [Sign up for Bunny.net (affiliate link)](https://bunny.net?ref=kmaemjuwiy) · [Command reference](docs/COMMANDS.md) · [What's new](CHANGELOG.md)

*The maintainer may earn a commission if you sign up through the affiliate link.*

![jModGuard WebUI showing moderation activity and membership trends for an example Discord server](docs/screenshots/webui-analytics.png)

*Command Center shows 30 days of moderation activity and membership trends for Maple Workshop, a fictional server.*

## Highlights

- **Moderation in Discord.** Warn, time out, kick, or ban with prefix and slash commands. Use `/help` to find commands in chat. Build custom commands from actions such as replies, role changes, and log messages. [Commands](docs/COMMANDS.md)
- **Automod you can tune.** Catch repeated text and images, floods, mass mentions, and unwanted links. Set exemptions and test general rules in dry-run before enabling enforcement. Keep a separate list of known spam messages and URL patterns. [Automod](docs/AUTOMOD.md) · [Image and text spam](docs/IMAGE-SPAM.md) · [Known spam](docs/KNOWN-SPAM.md)
- **Multi-server WebUI.** Sign in with Discord to review cases, bans, and trends. Configure rules, commands, and templates per server, with global defaults managed by the bot owner. [WebUI guide](docs/WEBUI.md)
- **Discord-native logging.** Route joins, edits, deletes, and moderation actions to channels you choose, with editable message templates. Selected moderation records stay available for review. [Log templates](docs/TEMPLATES.md) · [Logging and data retention](docs/LOGGING-DATA.md)

![Sample jModGuard automod log embed showing the action, member, channel, reason, and rule](docs/screenshots/bot-log-preview.png)

*The WebUI preview of a customized message the bot can post to a Discord log channel.*

## Getting started

### Deploy on Bunny.net

The standard deployment runs the bot and API in private Magic Containers, stores data in Bunny Database, and serves the WebUI from Bunny Storage through Bunny CDN.

1. [Create a Discord application](docs/SETUP.md#2-create-the-discord-application) and collect its bot token and OAuth credentials.
2. Follow the [Bunny.net deployment guide](docs/DEPLOY-BUNNY.md). After choosing the public WebUI hostname, [configure the HTTPS OAuth redirect and invite the bot to your server](docs/DEPLOY-BUNNY.md#discord-application-required-for-bunny) before creating the containers.
3. Sign in to the WebUI and [set up your rules, commands, and log channels](docs/SETUP.md#9-recommended-first-time-configuration).

### Other deployments

You can also [self-host on Linux](docs/SETUP.md) or [deploy on AWS EC2](docs/DEPLOY-AWS.md) with a local SQLite file or a compatible remote libSQL database. See the [installation guide](docs/INSTALL.md) for supported deployment options.

Before starting either service with a remote libSQL core, configure a separate shared guild database and choose an evidence backend. [Remote database prerequisites](docs/CONFIGURATION.md#environment-only-tenant-stores)

For an existing installation, check the [upgrade guide](docs/UPGRADE.md) and [database compatibility and recovery notes](docs/DATABASE-BASELINE.md) before updating.

## Documentation

| Topic | Guides |
| --- | --- |
| Running an instance | [Configuration](docs/CONFIGURATION.md) · [Release channels](docs/RELEASES.md) · [Hosting costs](docs/COST.md) |
| How it works | [Bot and API architecture](docs/ARCHITECTURE.md) · [Implementation status](docs/OVERHAUL.md) · [Technical research](docs/RESEARCH.md) |
| Privacy and terms | [Public policy pages](docs/WEBUI.md#public-policy-pages) · [Privacy Policy](crates/api/src/web/legal/privacy.html) · [Terms of Service](crates/api/src/web/legal/terms.html) |

## Contributing

See the [development notes](development.md) for local setup and validation and the [architecture guide](docs/ARCHITECTURE.md#source-layout) for the source layout. Run the affected checks before submitting a pull request. [CI and review tooling](docs/CI.md) · [Pullfrog commands](docs/PULLFROG.md)

## Support

For install or startup problems, start with [setup troubleshooting](docs/SETUP.md#11-troubleshooting). Report project bugs and request features through [GitHub Issues](https://github.com/jatmn/jModGuard/issues). For questions about data held by a particular instance, use the operator contact listed in that instance's Privacy Policy.

## License

jModGuard is **source available** under the Apache License 2.0 with the Commons Clause License Condition v1.0. Personal use, internal business use, and running it for a business's own free Discord community are allowed under those terms. Selling jModGuard or charging for a product or service whose value derives entirely or substantially from it requires a separate written license from jatmn. [Full license terms](LICENSE.md)
