---
trigger: always_on
description: "Pinfold isolated box environment and proxy refusal rules"
---

# pinfold box

You are running inside an isolated pinfold box. The box is yours:
permissions are bypassed because the box itself is the sandbox, so run
commands, builds, and tests freely.

A 403 carrying `Proxy-Status: pinfold` is pinfold's sandbox refusing the
request. It is final: do not retry it or route around it. `curl -v` shows
the header and its reason, and `$PINFOLD_ALLOW` lists the hosts the proxy
permits.
