# Security Policy

## Scope

Security reports cover flaws that break `smenos` isolation boundaries when
`"sandbox": "bwrap"` is active:

- Escaping `bubblewrap` filesystem, PID, or `--unshare-net` confinement from an
  agent, sandboxed judge, or sandboxed custom referee stage.
- Exposing host `auth_file` credentials, `<run>/config.json`,
  `<run>/control.sock`, or masked `/package/judge`, `/package/referee`, and
  `/package/manifest.json` entries inside an agent sandbox.
- Bypassing host reverse-proxy URL/path restrictions or cross-agent submission
  spool isolation (`<run>/submit/<agent>/` and `<run>/submit-work/`).

Runs configured with `"sandbox": "none"` or `"allow_host_network": true` grant
host access by configuration and are not sandbox bypasses.

## Reporting a Vulnerability

Do not open a public GitHub issue for security vulnerabilities. Report them
privately through GitHub Security Advisories:

<https://github.com/vitsalis/smenos/security/advisories/new>

Include a minimal reproduction (`config.json`, `manifest.json`, and command
output) showing the boundary violation.
