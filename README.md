# snowmock

A local Snowflake emulator written in Rust: run unmodified Snowflake clients without an account, and learn how Snowflake works inside by building its architecture.

> **Status: early releases (0.x).** The Snowflake driver protocol works for the Node.js and Python drivers and the Terraform provider (the clients under `clients/` that are tested), with a growing SQL surface; see the compatibility notes for what differs. Not affiliated with or endorsed by Snowflake Inc.

## Why

- **Test without an account or credits.** Point the official Node.js, Python or Go driver, the Snowflake CLI, or the Terraform provider at `localhost`.
- **Learn the internals.** snowmock copies Snowflake's three layers: cloud services (metadata, planning, policies), compute (virtual warehouses) and storage (immutable micro-partitions). Time Travel, zero-copy clone, streams and pruning fall out of the same storage design, and each feature ships with a note on how Snowflake does it.
- **Measured fidelity.** Every Snowflake command has a level (L0–L3) in `registry/features.yaml`; L3 means verified against real Snowflake.
- **Known differences are written down.** [docs/compatibility.md](docs/compatibility.md) lists what doesn't match Snowflake yet and what recordings from a real account showed.

## Quick start

```sh
docker run --rm -p 8080:8080 ghcr.io/yusukensanta/snowmock:latest
curl localhost:8080/healthz
```

From source: `cargo run -- --log-format pretty`.

Image variants: `latest` (server only), `dev` (with Node, Python, Snow CLI, Terraform), `record` (with mitmproxy), `ci`. Build your own mix with `docker build --build-arg WITH_NODE_SDK=true ...`; see `docker/Dockerfile`.

## Roadmap

Milestones M0–M8 track the plan, from the driver protocol (M1) through storage, SQL breadth, Time Travel, governance and Terraform, warehouses and the scheduler, monitoring, to v1.0. See the [milestones](https://github.com/yusukensanta/snowmock/milestones).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Issues labelled `good first issue` are a good start.

## Licence

Apache-2.0. "Snowflake" is a trademark of Snowflake Inc.; snowmock is an independent project.
