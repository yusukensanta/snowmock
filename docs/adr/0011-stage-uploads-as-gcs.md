# ADR 0011: A `PUT` uploads to snowmock itself, as if to Google Cloud Storage

Status: accepted (2026-12-25)

## Context

A `PUT` doesn't send a file to Snowflake. The server answers with a place in the account's cloud storage and credentials for it, and the driver uploads the file there itself, with the storage service's own protocol: S3, Azure Blob Storage or Google Cloud Storage (GCS).

snowmock has no cloud storage, so it has to give drivers a place they can upload to. Three ways were looked at:

- **A local directory** (`locationType: LOCAL_FS`). Older drivers copy the file to a path. It only works when the driver and snowmock share a file system, so not across a container boundary. The Python connector 5.x no longer has it: its transfer code is a native core that knows only S3, Azure and GCS.
- **S3 or Azure.** Both need a second service that speaks the protocol (signed requests, multipart uploads, block lists), either bundled or built into snowmock.
- **GCS.** A driver uploads a file with one `PUT` request, and asks whether it is already there with one `HEAD`. The answer to the SQL `PUT` may name another endpoint than Google's, with `http://`.

## Decision

- snowmock answers every `PUT` with `locationType: GCS` and an `endPoint` that is its own address, taken from the request's `Host` header.
- The server has routes for `HEAD`, `PUT` and `GET /storage/<key>`, which are the GCS requests that drivers make. A `GET` statement is answered the same way as a `PUT`, and the driver downloads from snowmock.
- No encryption key is sent, so drivers upload the file as it is (after their own gzip).
- The uploaded bytes go to the same object store as the micro-partitions, under `stages/`.

## Consequences

- Uploads work wherever the driver can reach snowmock, with no shared directory and no second service.
- What a driver sees differs from any real account: the cloud is always GCS, there are no credentials worth the name, and nothing is encrypted. A test that inspects the `PUT` answer itself will notice. The differences are listed in [the stages note](../internals/stages.md).
- It relies on drivers honouring `endPoint` for GCS. The Python connector 5.4.0 does (the end-to-end suite uploads with it). Its versions before 5, the JDBC driver and the Go driver do so only for `https://`; they get a `presignedUrl` for each file instead, which GCS accounts had before access tokens, and which goes to the same routes. The answer depends on the client for this one purpose (#480). Other drivers have to be tried one by one before snowmock claims them.
- The upload routes take any request, like the rest of snowmock ([SECURITY.md](../../SECURITY.md)).
- If a driver ever needs S3 or Azure, the same stage store can get more routes. The SQL side doesn't change.
