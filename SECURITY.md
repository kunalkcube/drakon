# Security policy

## Reporting a vulnerability

Please report security problems privately through
[GitHub private vulnerability reporting](https://github.com/kunalkcube/drakon/security/advisories/new),
not in a public issue or pull request.

Include the Drakon version (`drakon --version`), your OS, and the steps to reproduce. Leave real API keys and
tokens out of the report. You will get a reply once the report has been looked at, and credit in the advisory
if you want it.

## Supported versions

Fixes go into the latest release only.

## What counts

Drakon runs model-chosen shell commands with your permissions and has no sandbox; that is by design, and a model
doing something harmful with that access is not by itself a vulnerability. These are in scope:

- Credentials (`auth.json`, saved API keys) stored with wider permissions than `0600`, or shown in logs, traces,
  the UI or error messages.
- Code from a repository running before you trust that folder: project `AGENTS.md`, skills, commands or hooks.
- Shadow-git snapshots or undo reading or writing outside `$DRAKON_HOME/snapshots`, or touching the project's own
  `.git`, or following links out of the working folder.
- The ACP MCP broker leaking secrets beyond its private temp file, or to another session.
- Model or sign-in requests following redirects, or sending credentials to a host other than the configured one.
