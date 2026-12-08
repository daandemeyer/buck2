---
id: remote_execution
title: Remote Execution
---

Buck2 can use services that expose
[Bazel's remote execution API](https://github.com/bazelbuild/remote-apis) in
order to run actions remotely.

Buck2 projects have been successfully tested for remote execution against
[EngFlow](https://www.engflow.com/),
[BuildBarn](https://github.com/buildbarn/bb-remote-execution) and
[BuildBuddy](https://www.buildbuddy.io). Sample project configurations for those
providers are available under
[examples/remote_execution](https://github.com/facebook/buck2/tree/main/examples/remote_execution).

## RE configuration in `.buckconfig`

Configuration for remote execution can be found under `[buck2_re_client]` in
`.buckconfig`.

Keys supported include:

- `address` - the default for `engine_address`, `action_cache_address` and
  `cas_address`.
- `engine_address` - address to your RE's engine.
- `action_cache_address` - address to your action cache endpoint.
- `cas_address` - address to your content-addressable storage (CAS) endpoint.
- `asset_address` - address to your
  [Remote Asset API](https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/asset/v1/remote_asset.proto)
  endpoint. Unlike the other addresses, it doesn't default to `address`.
- `tls_ca_certs` - path to a CA certificates bundle. This must be PEM-encoded.
  If none is set, a default bundle will be used. This path contains environment
  variables using shell interpolation syntax (i.e. $VAR). They will be
  substituted before reading the file.
- `tls_client_cert` - path to a client certificate (and intermediate chain), as
  well as its associated private key. This must be PEM-encoded. This path can
  contain environment variables using shell interpolation syntax (i.e. $VAR).
  They will be substituted before reading the file.
- `http_headers` - HTTP headers to inject in all requests to RE. This is a
  comma-separated list of `Header: Value` pairs. Minimal validation of those
  headers is done here. This can contain environment variables using shell
  interpolation syntax ($VAR). They will be substituted before reading the file.
- `instance_name` - an instance name to pass on execution, action cache, and CAS
  requests.

Buck2 uses `SHA256` for all its hashing by default. If your RE engine requires
something else, this can be configured in `.buckconfig` as follows:

```ini
[buck2]
# Accepts BLAKE3, SHA1, or SHA256
digest_algorithms = BLAKE3
```

The RE engine and its cache have to support the digest function that Buck2
uses. Buck2 asks them which digest functions they support, and an action fails
when it needs a server that does not list the function.

To upload the files that `download_file` and `http_archive` fetch to the CAS,
set `upload_downloads_to_cas = true` in the `[buck2]` section. Other machines
then get these files from the CAS instead of the URL. Buck2 uploads a file only
if it has a SHA1 or SHA256 checksum that the CAS digest algorithms allow, and
its size is known from `size_bytes` or from the server. `--no-remote-cache`
disables the upload, unless you also give `--write-to-cache-anyway`.

When `upload_downloads_to_cas` is enabled and `asset_address` is set, Buck2
also pushes each file that it uploads or finds in the CAS to the Remote Asset
API, under its URLs and a `checksum.sri` qualifier. The server then knows which
blobs are downloaded files and can keep them longer than action outputs. A push
needs the file in the CAS, so Buck2 then also uploads a file whose checksum
isn't of a CAS digest algorithm, under the digest that it computes during the
download. The qualifier holds the checksum that serves as the CAS digest. When
there is none, it holds the SHA256 checksum, or the SHA1 checksum when there is
no SHA256 checksum.

When `asset_address` is set, Buck2 also asks the Remote Asset API for a download
before it fetches the URL. A download with `size_bytes` is asked for after the
CAS lacks the file and it isn't on disk from an earlier build, because the
server may fetch the file into the CAS from elsewhere. A download without
`size_bytes` is asked for first, and the answer replaces the HEAD request to the
URL for the size. Buck2 asks only when the checksum serves as the CAS digest,
and it uses the answer only when it names that digest at the declared size, if
any, and the CAS holds the file. Buck2 doesn't push a file that the Remote Asset
API answered for.

## RE platform configuration

Next, your build will need an
[execution platform](../concepts/glossary.md#execution-platform)
that specifies how and where actions should be executed. For a sample platform
definition that sets up an execution platform to utilize RE, take a look at the
[EngFlow example](https://github.com/facebook/buck2/blob/main/examples/remote_execution/engflow/platforms/defs.bzl),
[BuildBarn example](https://github.com/facebook/buck2/blob/main/examples/remote_execution/buildbarn/platforms/defs.bzl),
or the
[BuildBuddy example](https://github.com/facebook/buck2/blob/main/examples/remote_execution/buildbuddy/platforms/defs.bzl).

To enable remote execution, configure the following fields in
[CommandExecutorConfig](../api/build/CommandExecutorConfig.md)
as follows:

- `remote_enabled` - set to `True`.
- `local_enabled` - set to `True` if you also want to run actions locally.
- `use_limited_hybrid` - set to `False` unless you want to exclusively run
  remotely when possible.
- `remote_execution_properties` - other additional properties.
  - If the RE engine requires a container image, this can be done by setting
    `container-image` to an image URL, as is done in the example above.
