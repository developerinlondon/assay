# NeutronID large files: live gate and lossy-link run

Recorded 2026-12-17 from the lab, against the `agentid-files` iDrive e2 bucket (`eu-central-1`) with
the engine's own key (OpenBao `applications/agentid/files`), at assay head `877775b5`. Re-run with
`scripts/files-live-e2.sh` (add `six_hundred_mib_over_a_lossy_link` for the long run). CI runs the
same round-trip and probe against a pinned silo server (`scripts/files-live-minio.sh`, job
`files-live`).

## Gate (§3, §18.3 item 14)

| Check                                                                      | e2 result                                                                           |
| -------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| Presigned `UploadPart` with a wrong `content-length`                       | 403                                                                                 |
| Same URL with the signed length                                            | 200                                                                                 |
| `ListParts`, `CompleteMultipartUpload`, `HeadObject`, ranged GET           | as expected                                                                         |
| Presigned GET with both `response-*` overrides                             | 200, overridden type, `attachment`                                                  |
| `AbortMultipartUpload`, then `ListParts`                                   | `NoSuchUpload`                                                                      |
| `ListMultipartUploads` by prefix                                           | finds the upload (the orphan-upload sweep needs this; silo lists only by exact key) |
| Conformance probe (`files::probe::run`)                                    | `Conformant`                                                                        |
| Deployment marker: first boot writes both copies; deleting the bucket copy | breaker opens                                                                       |

CORS preflight and the lifecycle read-back belong to the bucket provisioning (eda/infra !434), not
this run.

## 600 MiB over a lossy link (§14 end to end)

`six_hundred_mib_over_a_lossy_link`: one 600 MiB file (629 145 600 bytes) in 75 parts of 8 MiB,
uploaded through the engine's `/uploads` routes the way a phone client would, with failures injected
on the client side:

- 10 part PUTs die mid-body (half the bytes sent, then the connection drops);
- 8 parts are never sent on the first pass (the app was killed);
- the client resumes from `GET /uploads/{id}` (`missing_parts` named exactly those 18) and
  `POST /uploads/{id}/sign`, re-PUTs them, and completes.

The engine then verified the SHA-256 by streaming the object back from e2, and the download through
the `302` URL was dropped after 100 MiB and resumed with `Range`. The downloaded bytes hashed to the
declared digest.

| Phase                           | Elapsed |
| ------------------------------- | ------- |
| All parts stored (incl. resume) | 30 s    |
| Verified (`ready`)              | 40 s    |
| Downloaded and checked          | 49 s    |

Loss was injected in the client rather than with netem (the lab run has no root); the protocol paths
exercised are the same: a part whose body never completes is not stored, `ListParts` reports it
missing, and a fresh URL replaces it.

## Notifications

Threshold crossings publish `storage.threshold` engine events and audit rows. Email delivery waits
for the NotificationMailer that the 0.7.9 build adds; this release does not send email.
