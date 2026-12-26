---
category: Registries
tagline: Upload-Post social publishing — video, photo and text posts from media URLs, scheduling, per-platform status, analytics and comments
---

## assay.uploadpost

A client for the [Upload-Post](https://docs.upload-post.com) API: profiles and their connected
social accounts, publishing video, photo and text posts, scheduling, upload status, history,
analytics, comments and best times.

```lua
local uploadpost = require("assay.uploadpost")
local c = uploadpost.client({ api_key = env.get("UPLOAD_POST_API_KEY") })

local receipt = c:publish_video({
  profile = "example-profile",
  platforms = { "tiktok", "youtube" },
  video = "https://example.com/clip.mp4",
  title = "A title",
  idempotency_key = "clip-42",
  options = { privacyStatus = "unlisted" },
})

if receipt.state == "accepted" then
  local upload = c:await(receipt.request_id)
  for _, p in ipairs(upload.platforms) do print(p.platform, p.success, p.url or p.error or p.message) end
  if not upload.succeeded then error("upload " .. upload.outcome) end
end
```

The key comes from `opts.api_key` or `UPLOAD_POST_API_KEY`. `opts.base_url` overrides
`https://api.upload-post.com/api`; it must be https, except for a server on loopback.

### Functions and what they touch

**read** changes nothing, **write** changes state in the account, **public** publishes to a live
audience or changes what will be published.

| Function                                     | Effect | Call                                    |
| -------------------------------------------- | ------ | --------------------------------------- |
| `c:me()`                                     | read   | `GET /uploadposts/me`                   |
| `c:profiles()`                               | read   | `GET /uploadposts/users`                |
| `c:profile(username)`                        | read   | `GET /uploadposts/users/{username}`     |
| `c:create_profile(username, {display_name})` | write  | `POST /uploadposts/users`               |
| `c:delete_profile(username)`                 | write  | `DELETE /uploadposts/users`             |
| `c:connect_link(username, opts)`             | write  | `POST /uploadposts/users/generate-jwt`  |
| `c:publish_video(post)`                      | public | `POST /upload`                          |
| `c:publish_photos(post)`                     | public | `POST /upload_photos`                   |
| `c:publish_text(post)`                       | public | `POST /upload_text`                     |
| `c:status(ref)`                              | read   | `GET /uploadposts/status`               |
| `c:await(ref, {attempts, poll_ms})`          | read   | the same, polled                        |
| `c:history(opts)`                            | read   | `GET /uploadposts/history`              |
| `c:scheduled_posts(opts)`                    | read   | `GET /uploadposts/schedule`             |
| `c:scheduled_post(job_id)`                   | read   | `GET /uploadposts/schedule/{job_id}`    |
| `c:edit_scheduled(job_id, changes)`          | public | `PATCH /uploadposts/schedule/{job_id}`  |
| `c:cancel_scheduled(job_id)`                 | write  | `DELETE /uploadposts/schedule/{job_id}` |
| `c:analytics(profile, platforms, opts)`      | read   | `GET /analytics/{profile}`              |
| `c:comments(profile, platform, opts)`        | read   | `GET /uploadposts/comments`             |
| `c:best_times(profile, platform, opts)`      | read   | `GET /uploadposts/best-times`           |
| `c:facebook_pages(profile?)`                 | read   | `GET /uploadposts/facebook/pages`       |
| `c:linkedin_pages(profile?)`                 | read   | `GET /uploadposts/linkedin/pages`       |
| `c:pinterest_boards(profile?)`               | read   | `GET /uploadposts/pinterest/boards`     |

The `access_url` from `connect_link` lets whoever holds it connect accounts to the profile, so treat
it as a secret. The vendor clears every saved connect-page setting the call does not send unless
`preserve_settings = true`.

### Publishing

| Field             | Required         | Sent as                                                     |
| ----------------- | ---------------- | ----------------------------------------------------------- |
| `profile`         | yes              | `user`                                                      |
| `platforms`       | yes              | `platform` (array)                                          |
| `video`           | `publish_video`  | `video`, a public http(s) URL                               |
| `photos`          | `publish_photos` | `photos` (array of public http(s) URLs)                     |
| `title`           | `publish_text`   | `title`; on a text post it is the text                      |
| `description`     | no               | `description`                                               |
| `caption`         | no               | `caption`                                                   |
| `scheduled_date`  | no               | ISO 8601; cannot be combined with `queue`                   |
| `timezone`        | no               | IANA name for `scheduled_date`, UTC when absent             |
| `queue`           | no               | `add_to_queue`                                              |
| `first_comment`   | no               | `first_comment`                                             |
| `external_id`     | no               | your label, echoed back; it does not prevent duplicates     |
| `request_id`      | no               | your own id to poll with if the response is lost            |
| `idempotency_key` | no               | `Idempotency-Key` header                                    |
| `options`         | no               | merged into the body: `facebook_page_id`, `subreddit`, etc. |

A field the module does not know is refused, so a misspelt `scheduled_date` cannot publish at once.
`options` may not carry any post field name from the table above, `user`, `platform`, `add_to_queue`
or `async_upload`. A platform name may not contain a comma.

An option that looks like scheduling (`schedul`, `queue`, `publishat`, `publishdate`, `postat` or
`timezone`, ignoring case, `_` and `-`) is refused, because the vendor ignores a name it does not
know and would publish at once. The documented `mastodon_scheduled_at`, `gbp_scheduled_time` and
`youtube_publish_at` pass.

That check cannot catch every misspelling. An option name the module does not know is sent to
Upload-Post as given, so a misspelt schedule name it cannot recognise may publish at once. Schedule
with the post fields `scheduled_date` (with `timezone`) or `queue`, which are checked. Every request
asks for asynchronous upload (`async_upload = true`).

`caption` is in none of the vendor's upload request schemas; its prose documentation names it only
as an alternative to `description`. Prefer `description`.

The receipt has `state` (`accepted`, `scheduled`, `pending_approval` or `finished`), `request_id`,
`job_id`, `scheduled_date`, `total_platforms`, `idempotent_replay` and `raw`. A scheduled or queued
post answers with a `job_id`: poll it with `c:status({ job_id = receipt.job_id })`.
`state ==
"accepted"` means the upload was taken, not that anything is live.

**A publish is sent once.** The module never retries it and follows no redirect, because a second
send can post twice. Read the error's `outcome` before sending again (see [Errors](#errors)). If the
call carried an `idempotency_key`, repeating it with the SAME key returns the existing job instead
of creating another. If it carried none, check status, history or the account before trying again: a
key added on the repeat does not protect against the first request.

Media is passed by URL only. The runtime HTTP client gives up after 30 seconds; the vendor fetches
some sources (Google Drive links) before it answers, which can exceed that.

### Status

`c:status("request-id")` or `c:status({ job_id = "..." })` answers with:

| Field                                     | Meaning                                                         |
| ----------------------------------------- | --------------------------------------------------------------- |
| `status`                                  | the vendor's word                                               |
| `terminated`                              | `completed`, `failed` or `retryable`                            |
| `halted`                                  | `pending_approval`, `draft`, `rejected`, `withdrawn`, `expired` |
| `outcome`                                 | `succeeded`, `partial`, `failed` or `unfinished`                |
| `succeeded`                               | true only when every platform of a completed upload did         |
| `platforms`                               | one entry per result, each with `platform` and `success`        |
| `succeeded_platforms`, `failed_platforms` | platform names, filled once `terminated`                        |

The vendor reports `failed` when a request saw no activity for over an hour or a platform never
reported, so a post may still be live: check the account before sending it again. A platform that
never reported is in neither list.

Each row of `platforms` keeps the vendor's fields. `url` falls back to `post_url`, `post_id` to
`platform_post_id` and `error` to `error_message`.

`completed` means every platform has a final result, not that each one worked: read `succeeded`. A
skipped platform (no account connected) counts as not successful. A TikTok result with
`fallback_to_inbox` went to the account's drafts and is not live.

`await` polls every 10 seconds for at most 60 attempts by default (`poll_ms`, `attempts`). It stops
on a terminated or halted state, and on a 401 or 403. When the budget runs out it returns the last
upload seen with `terminated = false`; a failed read costs an attempt and is reported as
`poll_error`.

### Errors

Methods raise a table that prints as a sentence. Its fields can be read without parsing that
sentence:

| Field        | Meaning                                                                         |
| ------------ | ------------------------------------------------------------------------------- |
| `outcome`    | `not_sent`, `refused` or `unknown`                                              |
| `status`     | the HTTP status, absent when there was no response                              |
| `message`    | the sentence                                                                    |
| `request_id` | on a publish, the vendor's id or the one you gave, when there is one            |
| `job_id`     | on a publish whose accepted response could not be used, when the vendor sent it |

- `not_sent`: the module refused the arguments, or assay's read-only mode blocked the write; nothing
  left this process.
- `refused`: the vendor turned it down (400, 401, 402, 403, 404, 405, 406, 410, 413, 415, 422, 429).
- `unknown`: everything else, including a dropped connection, a timeout, any redirect, 408, 409, 5xx
  and a 2xx answer that cannot be used. Something may have changed. For a publish, check `c:status`
  or `c:history`, or, only if the call carried one, repeat with the SAME `idempotency_key`; for an
  edit or a cancel, read the scheduled post.

```lua
local ok, err = pcall(c.publish_text, c, post)
if not ok and err.outcome == "unknown" then
  -- do not send it again under a new key
end
```

The vendor's `error_code` and message are in the sentence (429 with `Retry-After` when sent). The
key is redacted from errors and from returned bodies.

### Scheduled posts, history and lookups

```lua
c:history({ profile = "example-profile", status = "failed", page = 1, limit = 20 })
c:scheduled_posts({ profile = "example-profile", limit = 20 })
c:edit_scheduled(job_id, { scheduled_date = "2030-01-01T09:00:00Z", title = "New title" })
c:cancel_scheduled(job_id)

c:analytics("example-profile", { "instagram", "tiktok" })
c:comments("example-profile", "instagram", { post_url = "https://example.com/p/1" })
c:best_times("example-profile", "tiktok", { timezone = "Europe/Madrid" })
c:facebook_pages("example-profile")   -- ids for options.facebook_page_id
c:linkedin_pages("example-profile")   -- ids for options.target_linkedin_page_id
c:pinterest_boards("example-profile") -- ids for options.pinterest_board_id
```

### Not covered

`/upload_document` accepts multipart form data only and is left out. So are Telegram payments,
FFmpeg jobs, live streams, direct messages and phone numbers.
