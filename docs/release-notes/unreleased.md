# Unreleased

## Interrupting a process launch

If Ctrl-C arrived just as `std/process` started a child, `ntnt run` could exit before it knew to stop that child. Shutdown now waits for in-flight launches to register or fail before it collects the children to stop. New launches are refused once shutdown begins.

## Run HTTP Intent checks in parallel

Use `ntnt intent check server.intent --port 0` to let each app bind its own loopback port. The runner gets the port directly from the listening app, so parallel checks need no reserved port or fixed startup delay. Apps that explicitly request a non-loopback host cannot use this mode. The default remains 18081. Native-only checks and isolated journeys are unchanged.
