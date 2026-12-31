# Deployment Guide for NTNT Applications

This guide covers deploying NTNT applications to production — web servers, background job workers, databases, and scaling.

## Architecture Overview

A typical ntnt production deployment:

```
Internet → Cloudflare Edge (SSL, CDN, DDoS)
              ↓
           cloudflared tunnel
              ↓
     ┌────────────────────┐
     │   ntnt web server   │  ← HTTP requests, enqueues jobs
     │   (server.tnt)      │
     └────────┬───────────┘
              │ shared KV store (Redis/SQLite)
     ┌────────┴───────────┐
     │   ntnt workers      │  ← processes background jobs
     │   (ntnt worker)     │
     └────────────────────┘
              │
     ┌────────┴───────────┐
     │   PostgreSQL/SQLite │  ← application data
     └────────────────────┘
```

**Key principle:** Web servers and workers are separate processes that share a job queue (Redis or SQLite). Scale them independently based on request volume vs. job throughput.

---

## Quick Start: Docker + Cloudflare Tunnel

The recommended deployment uses Docker with Cloudflare Tunnel:

- **Zero exposed ports** — cloudflared connects outbound, no firewall rules needed
- **Automatic SSL** — Cloudflare handles certificates
- **Built-in CDN** — static assets cached at edge
- **DDoS protection** — included free

### Dockerfile

ntnt apps use prebuilt base images with the ntnt binary included:

```dockerfile
FROM ntnt:0.4.6

WORKDIR /app

# Copy application files
COPY server.tnt .
COPY routes ./routes
COPY views ./views
COPY assets ./assets
COPY lib ./lib
COPY jobs ./jobs

# If using jobs directory
# COPY jobs ./jobs

RUN chown -R ntnt:ntnt /app
USER ntnt

EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -f http://localhost:8080/ || exit 1

CMD ["ntnt", "run", "server.tnt"]
```

### docker-compose.yml (Web Only)

```yaml
services:
  web:
    build: .
    container_name: my-ntnt-web
    restart: unless-stopped
    environment:
      - NTNT_TIMEOUT=${NTNT_TIMEOUT:-30}
      - DATABASE_URL=${DATABASE_URL:-}
    networks:
      - app-network
    # No ports exposed — only accessible via tunnel

  cloudflared:
    image: cloudflare/cloudflared:latest
    container_name: cloudflared
    restart: unless-stopped
    command: tunnel run
    environment:
      - TUNNEL_TOKEN=${CLOUDFLARE_TUNNEL_TOKEN}
    networks:
      - app-network
    depends_on:
      app:
        condition: service_healthy

networks:
  app-network:
    driver: bridge
```

---

## Background Jobs

ntnt includes a built-in background job system with priority queues, retry logic, and multiple storage backends (Redis, SQLite, Valkey).

### Defining Jobs

```ntnt
import { configure_queue, enqueue } from "std/jobs"

configure_queue(map { "store": "redis://redis:6379" })

job ProcessOrder on orders (retry: 3, timeout: 120) {
    perform(order_id) {
        let order = fetch("#{API_BASE}/orders/#{order_id}")
        // ... process order ...
    }
    on_failure(error, attempt) {
        notify_slack("Order failed: #{error} (attempt #{attempt})")
    }
}
```

### Running Workers

There are three ways to run job workers:

**1. Inline with web server** — simplest, good for small apps:
```ntnt
// server.tnt
work_async(map { "concurrency": 4 })  // background worker threads
listen(8080)                            // HTTP server
```

**2. CLI worker** — same source file, separate process:
```bash
ntnt worker server.tnt --concurrency 10
ntnt worker server.tnt --concurrency 5 --queues emails,payments
```

**3. Dedicated worker file** — separate concerns entirely:
```ntnt
// worker.tnt — no HTTP, just jobs
import "./lib/helpers.tnt"
import "./lib/jobs.tnt"

configure_queue(map { "store": "redis://redis:6379" })
work_jobs(map { "concurrency": 10 })  // blocks until Ctrl-C
```

### Job Directory Auto-Discovery

For apps with many jobs, use directory-based organization:

```ntnt
// server.tnt
jobs("jobs/")   // discovers all .tnt files in jobs/ directory
listen(8080)
```

```
my-app/
├── server.tnt
├── lib/
│   └── notifications.tnt
└── jobs/
    ├── send_email.tnt
    ├── process_order.tnt
    └── generate_report.tnt
```

Each job file is evaluated in the shared interpreter context. Job declarations are registered automatically. In dev mode, modified job files are detected and reloaded on the next request cycle.

---

## Scaling: Separate Web and Worker Processes

For production workloads, run web servers and workers as independent processes. This lets you scale each based on its actual load.

### Pattern 1: Same File, Different Entry Points

The simplest approach — one source file, two ways to run it:

```yaml
# docker-compose.yml
services:
  web:
    build: .
    command: ntnt run server.tnt
    # Handles HTTP requests, enqueues jobs

  worker:
    build: .
    command: ntnt worker server.tnt --concurrency 10
    # Processes jobs, no HTTP server

  worker-emails:
    build: .
    command: ntnt worker server.tnt --concurrency 5 --queues emails
    # Dedicated email queue worker
```

Workers expose a Unix control socket in private runtime storage, outside the source
checkout. Set `--worker-group` / `NTNT_WORKER_GROUP` for separate groups (several
processes may share one group) and use
the same identity with `ntnt workers status --dir /path/to/project`. For an
explicit deployment endpoint, set `--control-socket` / `NTNT_CONTROL_SOCKET` and
reserve its parent directory with `0700`. See [worker control sockets](worker-control.md)
for crash recovery, permissions, discovery rules, and Windows limitations.

`ntnt worker` evaluates the source file in Worker mode — `listen()`, `work_async()`, and `serve_static()` are automatically suppressed. Only job definitions, imports, and configuration run.

### Pattern 2: Separate Files

For larger apps where web and worker concerns diverge:

```ntnt
// server.tnt — web only
import "./lib/helpers.tnt"
jobs("jobs/")

configure_queue(map { "store": "redis://redis:6379" })
routes("routes/")
listen(8080)
```

```ntnt
// worker.tnt — jobs only
import "./lib/helpers.tnt"
jobs("jobs/")

configure_queue(map { "store": "redis://redis:6379" })
work_jobs(map { "concurrency": 10 })
```

```yaml
services:
  web:
    build: .
    command: ntnt run server.tnt

  worker:
    build: .
    command: ntnt run worker.tnt
    deploy:
      replicas: 3   # 3 worker instances × 10 concurrency = 30 parallel jobs
```

### Scaling Guidelines

| Component | Scale by | Typical ratio |
|-----------|----------|---------------|
| Web servers | Request volume | 1-5 instances |
| Workers | Queue depth / job duration | 1-10+ instances |
| Redis | Usually single instance | 1 (with replication for HA) |
| PostgreSQL | Query volume | 1 (with read replicas if needed) |

**Worker concurrency:** Each worker thread processes one job at a time. Set `--concurrency` based on job characteristics:
- **CPU-bound jobs** (image processing, computation): concurrency = CPU cores
- **I/O-bound jobs** (API calls, email): concurrency = 10-50
- **Mixed:** start at 10, adjust based on throughput metrics

---

## Database Configuration

### PostgreSQL (Recommended for Production)

Use PostgreSQL 17 or 18. The examples use 17 with a fresh data volume. For an existing cluster, use `pg_upgrade` or restore a verified backup into a new cluster. Never point a new major version at the old data directory. PostgreSQL 18's official Docker image also changes the default volume mount to `/var/lib/postgresql`.

```yaml
services:
  db:
    image: postgres:17
    restart: unless-stopped
    environment:
      POSTGRES_DB: myapp
      POSTGRES_USER: ntnt
      POSTGRES_PASSWORD: ${DB_PASSWORD}
    volumes:
      - pg-data:/var/lib/postgresql/data
    networks:
      - app-network

  web:
    environment:
      - DATABASE_URL=postgres://ntnt:${DB_PASSWORD}@db:5432/myapp

volumes:
  pg-data:
```

**Connection pooling:** ntnt reuses a process-local shared pool for each PostgreSQL connection string in each worker. `connect(url)` is the fast path; repeated calls with the same URL return new handles backed by the same shared pool.
```bash
export NTNT_DB_POOL_SIZE=5  # per-worker, per-database connection pool size
export NTNT_POSTGRES_MAX_SHARED_POOLS=32  # shared pools per worker, including pending opens
```

### SQLite (Simpler, Single-Server)

No separate service needed — SQLite runs embedded:

```ntnt
import { connect } from "std/db/sqlite"
let db = unwrap(connect("app.db"))
```

For jobs with SQLite backend:
```ntnt
configure_queue(map { "store": "sqlite:./jobs.db" })
```

**Note:** SQLite works well for single-server deployments. For multi-server (separate web + worker containers), use Redis for the job queue so both processes can access it.

### Redis (Job Queue Backend)

```yaml
services:
  redis:
    image: redis:7-alpine
    restart: unless-stopped
    volumes:
      - redis-data:/data
    networks:
      - app-network

volumes:
  redis-data:
```

---

## Cloudflare Tunnel Setup

### Create a Tunnel

1. Go to [Cloudflare Zero Trust](https://one.dash.cloudflare.com)
2. Navigate to **Networks** → **Connectors** → **Cloudflare Tunnels**
3. Click **Add a tunnel** → **Cloudflared** → name it
4. Copy the tunnel token from the install command

### Configure Public Hostname

In the tunnel configuration:
1. **Public Hostname** tab → **Add a public hostname**
2. Domain: select your domain
3. Service Type: `HTTP`
4. URL: `web:8080` (Docker service name + port)

### SSL/TLS Settings

In your domain dashboard:
- **SSL/TLS** → Encryption mode: **Full**
- **SSL/TLS** → **Edge Certificates** → Enable **Always Use HTTPS**

### Environment File

```bash
# .env (add to .gitignore!)
CLOUDFLARE_TUNNEL_TOKEN=your-token-here
DB_PASSWORD=your-db-password
NTNT_TIMEOUT=30
```

### Real Visitor IPs and Rate Limiting

Behind a tunnel, every request reaches NTNT from the `cloudflared` container, so the TCP peer is the tunnel, not the visitor. Tell NTNT which proxies to believe and which header carries the visitor's address.

Trust only the proxy. Anything inside a trusted range can set the header, so don't trust a network shared with the database, workers or other services. Put `cloudflared` and the web service on a small dedicated network with a pinned subnet, and trust that:

```yaml
# docker-compose.yml
services:
  web:
    networks: [app-network, edge]
    environment:
      NTNT_TRUSTED_PROXIES: "172.30.250.0/29"   # the edge network only
      NTNT_CLIENT_IP_HEADER: "CF-Connecting-IP"  # Cloudflare sets and overwrites this
      NTNT_RATE_LIMIT: "on"                       # off by default, in every environment
      NTNT_RATE_LIMIT_WRITE: "30/minute"          # per visitor; reads default to 600/minute
  cloudflared:
    networks: [edge]

networks:
  app-network:
  edge:
    ipam:
      config:
        - subnet: 172.30.250.0/29
```

- `web` and `cloudflared` are the only members of `edge`; `db`, `redis` and workers stay on `app-network`. For an even tighter rule, pin `cloudflared` with `ipv4_address` and trust that single address.
- To check an existing network's range: `docker network inspect <compose-project>_edge --format '{{(index .IPAM.Config 0).Subnet}}'` (Compose prefixes network names with the project name).
- `req.client_ip` is then the visitor's address. `req.ip` keeps its old, spoofable behaviour; use `client_ip` for limits, audit logs and abuse checks.
- Without `NTNT_TRUSTED_PROXIES`, every visitor shares the proxy's address and one budget. With the limiter on and no trusted proxies, NTNT warns once when a request arrives from a private, loopback, link-local or unique-local address (a public proxy address does not trigger the warning).
- Per-route limits (`export let rate = "5/minute"`) and `check_limit(key, rate)` are described in the AI Agent Guide.
- The limiter keeps state in process memory: it is per process, resets on restart and is not shared across hosts. It is not volumetric DDoS protection; keep Cloudflare's WAF and rate-limiting rules for floods.
- `ntnt test` and HTTP cases in `ntnt intent check` exercise the same built-in limiter as `ntnt run` when `NTNT_RATE_LIMIT=on`. To check the configured budget on one request, set `NTNT_RATE_LIMIT_HEADERS=all` and assert the `RateLimit-Limit` header. `check_limit` works independently of the switch.

---

## Full Production Example

A complete deployment with web server, workers, PostgreSQL, and Redis:

```yaml
services:
  # Web server — handles HTTP, enqueues jobs
  web:
    build: .
    command: ntnt run server.tnt
    restart: unless-stopped
    environment:
      - DATABASE_URL=postgres://ntnt:${DB_PASSWORD}@db:5432/myapp
      - REDIS_URL=redis://redis:6379
      - NTNT_ENV=production
    depends_on:
      db:
        condition: service_healthy
      redis:
        condition: service_started
    networks:
      - app-network

  # Background workers — process jobs, no HTTP
  worker:
    build: .
    command: ntnt worker server.tnt --concurrency 10
    restart: unless-stopped
    environment:
      - DATABASE_URL=postgres://ntnt:${DB_PASSWORD}@db:5432/myapp
      - REDIS_URL=redis://redis:6379
      - NTNT_ENV=production
    depends_on:
      db:
        condition: service_healthy
      redis:
        condition: service_started
    networks:
      - app-network

  # Cloudflare tunnel — only routes to web, not workers
  cloudflared:
    image: cloudflare/cloudflared:latest
    command: tunnel run
    restart: unless-stopped
    environment:
      - TUNNEL_TOKEN=${CLOUDFLARE_TUNNEL_TOKEN}
    depends_on:
      web:
        condition: service_healthy
    networks:
      - app-network

  # PostgreSQL
  db:
    image: postgres:17
    restart: unless-stopped
    environment:
      POSTGRES_DB: myapp
      POSTGRES_USER: ntnt
      POSTGRES_PASSWORD: ${DB_PASSWORD}
    volumes:
      - pg-data:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U ntnt"]
      interval: 5s
      timeout: 3s
      retries: 5
    networks:
      - app-network

  # Redis (job queue)
  redis:
    image: redis:7-alpine
    restart: unless-stopped
    command: redis-server --appendonly yes
    volumes:
      - redis-data:/data
    networks:
      - app-network

networks:
  app-network:
    driver: bridge

volumes:
  pg-data:
  redis-data:
```

**Note:** ntnt does not read `DATABASE_URL` or `REDIS_URL` automatically. Your app must read them explicitly:

```ntnt
// server.tnt
import { get_env } from "std/env"
import { configure_queue } from "std/jobs"
import { connect } from "std/db/postgres"

let db = unwrap(connect(get_env("DATABASE_URL") ?? "postgres://localhost/myapp"))
configure_queue(map { "store": get_env("REDIS_URL") ?? "sqlite:./jobs.db" })
```

---

## Alternative: Systemd (No Docker)

For single-server deployments without Docker:

### Install ntnt

```bash
git clone https://github.com/ntntlang/ntnt
cd ntnt
cargo build --release
sudo cp target/release/ntnt /usr/local/bin/
```

### Web Server Service

Create `/etc/systemd/system/ntnt-web.service`:
```ini
[Unit]
Description=NTNT Web Server
After=network.target postgresql.service redis.service

[Service]
User=www-data
WorkingDirectory=/var/www/myapp
ExecStart=/usr/local/bin/ntnt run server.tnt
Environment=NTNT_ENV=production
Environment=DATABASE_URL=postgres://ntnt:pass@localhost/myapp
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
```

### Worker Service

Create `/etc/systemd/system/ntnt-worker.service`:
```ini
[Unit]
Description=NTNT Job Workers
After=network.target postgresql.service redis.service

[Service]
User=www-data
WorkingDirectory=/var/www/myapp
ExecStart=/usr/local/bin/ntnt worker server.tnt --concurrency 10
Environment=NTNT_ENV=production
Environment=DATABASE_URL=postgres://ntnt:pass@localhost/myapp
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
```

Enable and start:
```bash
sudo systemctl daemon-reload
sudo systemctl enable ntnt-web ntnt-worker
sudo systemctl start ntnt-web ntnt-worker
```

---

## Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `NTNT_ENV` | `development` | `production` disables hot-reload, detailed errors |
| `NTNT_TIMEOUT` | `30` | Request timeout in seconds |
| `NTNT_MAX_BODY_SIZE` | `10MB` | Maximum request body size, in bytes or with a `KB`, `MB` or `GB` suffix. A larger request gets `413`. |
| `NTNT_MAX_BODY_VALUES` | `500000` | Maximum JSON values or form fields a handler can parse from one request body. |
| `NTNT_SECURITY_HEADERS` | `true` | Auto security headers (HSTS, X-Frame-Options, etc.) |
| `NTNT_SSRF_PROTECTION` | `true` (prod) | Block SSRF in `fetch()` |
| `NTNT_DB_POOL_SIZE` | `5` | Database connections per pool per worker |
| `NTNT_POSTGRES_MAX_SHARED_POOLS` | `32` | Positive shared-pool cap per worker, read once at first connect. Evicts unused LRU pools; returns recoverable Err if all slots are in use. Increase intentionally for more simultaneously live targets. |
| `NTNT_DETAILED_ERRORS` | `true` (dev) | Show stack traces in error responses |
| `NTNT_NETMON_ENABLE` | unset | Explicitly enable `std/netmon` protocol calls for the process |
| `NTNT_NET_ALLOW_PRIVATE` | unset | Process-level opt-in for `std/net` and `std/netmon` calls against private/loopback targets (each call must also pass `allow_private: true`) |
| `NTNT_TRUSTED_PROXIES` | unset | CIDRs whose client IP header is believed for `req.client_ip` |
| `NTNT_CLIENT_IP_HEADER` | `X-Forwarded-For` | Header read from trusted proxies (e.g. `CF-Connecting-IP`) |
| `NTNT_RATE_LIMIT` | `off` | `on` enables built-in per-visitor rate limiting; see the runtime reference for the other `NTNT_RATE_LIMIT_*` settings |

**Connections:** an app accepts up to three quarters of its open file limit, at most 10,000. Many hosts default to 1,024 files, which allows 768 connections. For a busy app with many live streams, raise the limit with `LimitNOFILE` in systemd or `ulimits` in Docker Compose. A warning in the log says when every connection is in use.

---

## Network Probe Capabilities (std/net)

`ping()` works unprivileged on most Linux hosts via datagram ICMP sockets, but
containers often disable them (`net.ipv4.ping_group_range` is empty in many
base images). `traceroute()` always requires a **raw** ICMP socket for
intermediate hops, regardless of method (`icmp`/`udp`/`tcp`). The `icmp` method
is cross-platform; the `udp` and `tcp` methods are **Linux-only** (and `tcp`
additionally needs a raw TCP socket). `NET_RAW` covers all of these.

To enable ICMP probes in Docker, grant `NET_RAW` to the service:

```yaml
services:
  app:
    image: your-ntnt-app
    cap_add:
      - NET_RAW
```

Alternatively, for `ping()` only, widen the unprivileged ping group range
instead of granting a capability:

```yaml
    sysctls:
      net.ipv4.ping_group_range: "0 2147483647"
```

Apps can check what is actually available at runtime — without sending any
traffic — via `net_capabilities()`:

```ntnt
import { net_capabilities } from "std/net"

let caps = net_capabilities()
// caps.ping, caps.traceroute, caps.traceroute_udp, caps.traceroute_tcp,
// caps.icmpv4_datagram, caps.icmpv4_raw, ...
```

When a capability is missing, `ping()` and `traceroute()` return a clear
`Err(String)` naming the problem instead of degrading silently.

### SNMP monitoring (`std/netmon`)

`snmp_get()` uses ordinary UDP sockets and does not require `NET_RAW`. Every
protocol call requires explicit process enablement with `NTNT_NETMON_ENABLE=1`.
Slice 1 accepts literal IPv4 and IPv6 targets only; hostname support is deferred
until the resolver can enforce one outer deadline across every candidate/query.
Private device addresses additionally use the same dual opt-in as `std/net`: set
`NTNT_NET_ALLOW_PRIVATE=1` for the process and pass `allow_private: true` to
the call. The SNMPv2c community must be loaded as an opaque `Secret`; plaintext
strings are rejected. Credential-bearing request and response buffers are
zeroized after use. This protects application handling, not the wire protocol:
SNMPv2c sends the community and payload without encryption or cryptographic
integrity, so use it only on a trusted management network or protected tunnel.

```bash
export NTNT_NETMON_ENABLE=1
export NTNT_NET_ALLOW_PRIVATE=1 # only when polling private/internal addresses
```

```ntnt
import { require_secret } from "std/secrets"
import { snmp_get } from "std/netmon"

let result = snmp_get(
    "10.0.50.1",
    map {
        "version": "2c",
        "community": require_secret("ROUTER_SNMP_COMMUNITY")
    },
    ["1.3.6.1.2.1.1.1.0"],
    map { "allow_private": true, "timeout_ms": 2000 }
)
```

Do not place community values directly in source, `.env` examples, command
arguments, or job payloads. Use `std/secrets` and declare the logical secret in
`ntnt.toml` for manifest-backed applications.

---

## Hot-Reload (Development Only)

In development (`NTNT_ENV=development`, the default), ntnt watches for file changes:

- **Source files** — main `.tnt` file and imported modules are reloaded on change
- **Route files** — `routes/` directory is rescanned for new/changed/deleted routes
- **Job files** — `jobs/` directory is rescanned for new/changed job definitions
- **Templates** — `views/` templates are reloaded via mtime-based cache invalidation

Hot-reload is disabled in production (`NTNT_ENV=production`).

**Job hot-reload limitations:** Changed perform block logic takes effect on the next job run. New imports or helper functions require a server restart (workers cache their interpreter at startup). Deleted job files leave ghost definitions until restart (harmless — never enqueued).

---

## Local Development with PostgreSQL

When migrating from SQLite to PostgreSQL, the dev workflow changes: you need a running database before `ntnt run` works. The recommended pattern is to run **just the database** in Docker while running the app natively for hot-reload.

### docker-compose.dev.yml

```yaml
services:
  db:
    image: postgres:17
    environment:
      POSTGRES_DB: app
      POSTGRES_USER: app
      POSTGRES_PASSWORD: dev
    ports:
      - "5432:5432"
    volumes:
      - pgdata:/var/lib/postgresql/data

volumes:
  pgdata:
```

### Makefile

```makefile
.PHONY: dev dev-db stop

dev: dev-db  ## Start database and run app with hot-reload
	DATABASE_URL=postgresql://app:dev@localhost/app ntnt run server.tnt

dev-db:  ## Start just the database
	docker compose -f docker-compose.dev.yml up -d db

stop:  ## Stop the database
	docker compose -f docker-compose.dev.yml down
```

### Usage

```bash
make dev          # Start Postgres + app (hot-reload enabled)
# Ctrl+C to stop the app; database stays running
make stop         # Stop the database when done
```

This preserves the zero-config feel of SQLite development while using PostgreSQL. The production `docker-compose.yml` runs everything in containers; the dev setup runs only the database in Docker.

> **Tip:** When an agent migrates your app from SQLite to PostgreSQL, ask it to create a `Makefile` or dev script so you don't have to remember the startup sequence.

---

## Troubleshooting

### Tunnel shows "Unhealthy"
- Check container logs: `docker compose logs cloudflared`
- Verify tunnel token in `.env`
- Ensure web container is running and healthy

### 502 Bad Gateway
- Check app logs: `docker compose logs web`
- Verify hostname URL matches Docker service name (`web:8080`)
- Test health endpoint: `docker compose exec web curl localhost:8080/`

### Jobs not processing
- Verify workers are running: `docker compose logs worker`
- Check job status: `ntnt jobs status server.tnt`
- Verify web and workers use the same Redis URL in `configure_queue()`
- Check for dead jobs: `ntnt jobs list server.tnt --status=dead`

### Workers crashing on startup
- Check for import errors: `docker compose logs worker`
- Verify the source file evaluates cleanly: `ntnt run server.tnt` (should start without errors)
- Worker mode suppresses `listen()` but all imports and job definitions must be valid

---

## Cloudflare Optimization (Optional)

### Domain Setup

If your domain isn't on Cloudflare yet:
1. Sign up at [cloudflare.com](https://cloudflare.com) → **Add a site**
2. Select the **Free** plan
3. Update your domain's nameservers to the ones Cloudflare provides
4. Wait for DNS propagation (5-30 minutes)

### Caching Static Assets

1. Go to **Caching** → **Cache Rules**
2. Create a rule:
   - **If**: URI Path starts with `/assets` or `/static`
   - **Then**: Cache eligible, Edge TTL: 1 month
3. Static files are now served from Cloudflare's global CDN

### Rate Limiting

1. Go to **Security** → **WAF** → **Rate limiting rules**
2. Create a rule:
   - **If**: URI Path contains `/api`
   - **Then**: Block for 10 minutes when rate exceeds 100 requests/minute

### Security Hardening

In your domain dashboard:
- **Security** → **Settings** → Enable **Bot Fight Mode** and **Browser Integrity Check**
- **Speed** → **Optimization** → Enable **Auto Minify** (JS, CSS, HTML) and **Brotli** compression

### Analytics

Analytics are automatically available in your Cloudflare dashboard under **Analytics & Logs** → **Traffic** (requests, visitors, bandwidth, geography, threats blocked).

For client-side analytics, enable **Web Analytics** (free): **Analytics & Logs** → **Web Analytics** → add site → copy JS snippet into your HTML templates.

---

## Production Checklist

- [ ] Environment variables configured (`.env` file, in `.gitignore`)
- [ ] `NTNT_ENV=production` set
- [ ] Health check endpoint responding
- [ ] SSL/TLS set to "Full" in Cloudflare
- [ ] "Always Use HTTPS" enabled
- [ ] Database backups configured
- [ ] Redis persistence enabled (`appendonly yes`)
- [ ] Container restart policy set (`restart: unless-stopped`)
- [ ] Worker concurrency tuned for job characteristics
- [ ] Job retry limits and timeouts configured
- [ ] Dead job monitoring in place (`ntnt jobs list --status=dead`)
- [ ] Logs accessible and monitored
- [ ] `robots.txt` and `sitemap.xml` deployed
