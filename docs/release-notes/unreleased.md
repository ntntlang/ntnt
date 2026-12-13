# Unreleased

## Run HTTP Intent checks in parallel

Use `ntnt intent check server.intent --port 0` to let each app bind its own loopback port. The runner gets the port directly from the listening app, so parallel checks need no reserved port or fixed startup delay. Apps that explicitly request a non-loopback host cannot use this mode. The default remains 18081. Native-only checks and isolated journeys are unchanged.
