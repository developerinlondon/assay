---
category: Builtins
---

## http

HTTP client and server. No `require()` needed. All responses return `{status, body, headers}`.
Options table supports `{headers = {["X-Key"] = "value"}}`.

Redirects are followed on the same origin (scheme, host, port). A redirect to another origin is
followed only when every caller header is one of `Accept`, `Accept-Language`, `Content-Type` or
`User-Agent`, the URL has no username or password, and no request body would be sent again.
Otherwise the call fails. To follow such a redirect, create a client with
`http.client({ follow_redirects = false })`, read `headers.location`, and request it without them.
An embedder that passes its own client to `create_vm` must build it with
`.redirect(assay::lua::builtins::http::redirect_policy())` for this rule to cover `http.*` and
`http.download`.

- `http.get(url, opts?)` → `{status, body, headers}` — GET request
- `http.post(url, body, opts?)` → `{status, body, headers}` — POST request (auto-JSON if table body)
- `http.put(url, body, opts?)` → `{status, body, headers}` — PUT request
- `http.patch(url, body, opts?)` → `{status, body, headers}` — PATCH request
- `http.delete(url, opts?)` → `{status, body, headers}` — DELETE request
- `http.serve(port, routes, opts?)` → blocks — Start HTTP server with async handlers
  - `opts.host`: IP address to listen on (e.g. `"127.0.0.1"`, `"::1"`). Default `0.0.0.0`
  - `http.serve_with_extra(port, routes, extra, opts?)` takes the same `opts`
  - `http.serve_capabilities.bind_host` is `true` on runtimes that honour `opts.host`; check it
    before relying on the option, since older runtimes ignore it and bind `0.0.0.0`
  - Routes: `{GET = {["/path"] = function(req) return {status=200, body="ok"} end}}`
  - Handlers receive `{method, path, body, headers, query}`, return
    `{status, body, json?, headers?}`
  - Handlers can call async builtins (`http.get`, `sleep`, etc.)
  - Header values can be a string or an array of strings. Array values emit the same header name
    multiple times — required for `Set-Cookie` with multiple cookies, and useful for `Link`, `Vary`,
    `Cache-Control`, etc.:
    ```lua
    return {
      status = 200,
      headers = {
        ["Set-Cookie"] = {
          "session=abc; Path=/; HttpOnly",
          "csrf=xyz; Path=/",
        },
      },
      body = "ok",
    }
    ```
  - SSE: return `{sse = function(send) send({event="update", data="hello", id="1"}) end}`
    - `send()` accepts: `event`, `data`, `id`, `retry` fields
    - Sets `Content-Type: text/event-stream` automatically
    - Stream closes when function returns
  - WebSocket upgrade (v0.15.1+): return `{ws = function(conn) ... end}` from any handler whose
    request carries `Upgrade: websocket`. `http.serve` validates the handshake, sends
    `101 Switching Protocols`, and hands the upgraded connection to the callback:
    ```lua
    GET = {
      ["/echo"] = function(req)
        return {
          ws = function(conn)
            while true do
              local msg = conn:read()           -- string, nil on close
              if not msg then break end
              conn:write(msg)                   -- text frame
              -- conn:write(bytes, { binary = true }) for binary frames
            end
          end,
          headers = { ["X-Shell-Allowed"] = "true" }, -- optional
        }
      end,
    }
    ```
    Connection methods: `conn:read()` (blocks until next text/binary frame, returns nil on close),
    `conn:write(data, opts?)` (`opts.binary=true` for binary frames), `conn:close(code?, reason?)`,
    `conn:is_closed()`. Field: `conn.peer_addr`. Ping/pong is handled automatically by the
    underlying tungstenite stack. For browser-shell bridging see [`assay.shell`](shell.md).
- `http.download(url, path, opts?)` → `integer` — Stream a URL to disk (v0.15.5+). Writes via temp
  file + atomic rename — partial downloads are removed on error.
  - `url` (string): URL to GET
  - `path` (string): destination file path; parent dirs are created if needed
  - `opts` (table, optional): `headers = {[name] = value}`, `timeout` (seconds, > 0)
  - Returns bytes written as an integer
  - Raises on 4xx/5xx, IO failure, or network failure; no partial file is left at `path` on error
  ```lua
  http.download(
    "https://example.com/release.tar.gz",
    "/tmp/release.tar.gz",
    { timeout = 300, headers = { ["User-Agent"] = "myapp/1.0" } }
  )
  ```
