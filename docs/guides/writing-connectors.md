# Add your own connector to Settings

Ship a program and a JSON file. Yunta draws the card, the setup form, project links and preferences. Your program talks to the provider. A host administrator reviews both files before anyone can install the connector.

If you already host the program yourself, follow [Write your own bridge](writing-bridges.md). Registering a bridge gives it no place in the installation catalog.

## Try an external package

[Beacon](../../examples/connectors/beacon) is an offline example for macOS and Linux with Python 3 at `/usr/bin/python3`. It accepts demo credentials, lists two sources and checks signed events. It never starts work or contacts a provider.

From the Yunta checkout, inspect [the form](../../examples/connectors/beacon/connector.json) and [the program](../../examples/connectors/beacon/yunta-bridge-beacon). Use a fresh local daemon with an available [credential store](connector-administration.md#configure-the-store). Prepare a candidate catalog outside the package.

```sh
umask 077
review=$(mktemp -d)
yunta bridge catalog --publisher 'Example Labs' examples/connectors/beacon > "$review/catalog.json"
cat "$review/catalog.json"
```

The command checks the manifest and computes two SHA-256 digests without executing the program. Check the publisher and the bytes against a source you trust. A digest from a download alone cannot identify its author. Approve this example only on a test host.

```sh
export YUNTA_CONNECTOR_CATALOG="$review/catalog.json"
yunta open
```

An existing daemon keeps its startup configuration. [Start it with the approved catalog](connector-administration.md#approve-private-packages) if Beacon is missing.

1. Open **Settings → Connectors**. Look for **Beacon** and the publisher **Example Labs**. Choose **Install**.
2. Use only the public demo values. Enter `beacon-demo` for **Client ID**, `demo-client-secret` for **Client secret** and `demo-webhook-secret` for **Webhook secret**. Choose **Connect demo account**.
3. Under **Preferences**, choose **Alerts only** and **Require a project**. Save, then choose **View projects** and open the checkout. Under **Incoming requests**, choose **Link Beacon projects**, select **Harbor** and save the link. Reopen the connection in **Manage accounts** to check the preferences and link.
4. Under **Webhooks**, find the local listener port. Replace `PORT` below with that number. Run this command on the host.

```sh
python3 - PORT <<'PY'
import hmac, http.client, sys
body = b'{"kind":"alert","project":"HARBOR"}'
signature = hmac.digest(b"demo-webhook-secret", body, "sha256").hex()
host = http.client.HTTPConnection("127.0.0.1", int(sys.argv[1]), timeout=5)
host.request("POST", "/beacon/events", body, {"x-beacon-signature": "sha256=" + signature})
print(host.getresponse().status)
PY
```

A valid alert returns `202` and Settings shows **Webhook verified**. With those preferences, a signed note returns `204` and a signed alert without a project returns `422`. A different body under the same signature returns `401`. Choose **Revoke connection**, then **Uninstall Beacon** before removing the entry from the catalog.

## Describe the connector

Start with Beacon's `connector.json`. Use the [manifest schema](../../crates/protocol/schemas/connector.json) in your editor. Keep the program beside it under `yunta-bridge-<name>`. Use a distinct lowercase name and a title people recognize. A host supplies the publisher. It rejects a repeated name or title.

- Use a short description of the work people can do, a public HTTPS setup guide and an accurate permission summary. For the logo, encode a square PNG in standard base64 without a URL prefix. Keep it within 256 pixels and 24 KiB. Omit it for a generic mark.
- Put account registration inputs in `fields`. The host asks for them during authorization and never returns stored values to Settings. Mark a field reusable only if separate accounts can share that app registration.
- Put public behavior choices in `options`. Give each one a stable lowercase key, label, hint and default. Use a toggle for an independent choice and a select for a closed set. The listener receives the selected values as JSON in `YUNTA_CONNECTOR_SETTINGS`. Keep credentials out of these choices.
- Use `links` for many-to-many project assignments. Use `groups` when a source can follow a team's projects or all permitted projects. The host still checks each person's current access. One event never implicitly requests every linked project.

Declare distinct absolute paths for the webhook endpoints. Use provider-specific headers such as `x-beacon-signature` or the standard webhook signature headers. The host forwards the original body. Your listener verifies its signature, timestamp and delivery identity before processing it. Beacon only demonstrates the signature check.

## Implement the program

Use any language. The [Rust bridge library](../../crates/bridge/src/managed.rs) implements the host protocol. The host runs a private copy of the executable in a clean environment. Package a self-contained executable or use a trusted system interpreter with an absolute path. Do not depend on the program's original filename, adjacent files or an interactive shell.

Read `YUNTA_CONNECTOR_MODE` on startup. Except for the support check, read one newline-terminated JSON value from stdin. Reserve stdout for the exact response. Never log the input, tokens, provider responses or authorization URLs.

| Mode | Contract |
| --- | --- |
| `support` | Write `managed yunta-bridge-<name> <program_version>` with a final newline and exit successfully. The package has its own release number. |
| `exchange` | Read a private [request](../../crates/protocol/schemas/connector-exchange-request.json), return one [reply](../../crates/protocol/schemas/connector-exchange-reply.json) and exit. Verify provider identity and permissions before issuing a short-lived grant. |
| `forge` | Read one [repository operation](../../crates/forge/schemas/request.json), write one [typed reply](../../crates/forge/schemas/reply.json) and exit. Only programs that declare forge support receive it. |
| `discover` | Read the runtime fields and return an [account and sources](../../crates/protocol/schemas/connector-discovery.json). Use stable IDs and unique sets of facts. Return display labels separately. |
| `run` | Bind only the address supplied with `--listen`. Use the supplied `--reader` and connection-specific `YUNTA_TOKEN` from stdin with the RPC address in `YUNTA_SERVER`. Write `ready` and a newline after binding. Exit when stdin closes. |

An issued grant keeps registration fields separate from the credentials its listener needs. Return the submitted fields without the one-use OAuth code or redirect. Keep private keys, client secrets and refresh tokens out of `runtime`. Use the declared access key for the short-lived token and the signing secret to verify deliveries. Use the same stable account, app and principal on renewal. For authorization code flows, the host owns the consent redirect and state. Return the rotated refresh token separately.

For a shared app callback, identify the account using JSON pointers in the callback selector. When each source needs a separate listener, include the source pointer and implement a scoped exchange for that source. The host passes its ID in `YUNTA_CONNECTOR_SOURCE`. A binding can pass the selected fact through `YUNTA_CONNECTOR_BINDING`, as one value per listener or a JSON array for a shared listener.

Record a verified delivery by creating an empty `signed-delivery-<receipt>` in `YUNTA_DATA_DIR`, using the value of `YUNTA_CONNECTOR_RECEIPT`. To act on a request, send the source facts and the linked person's account as described in [Act for a person](writing-bridges.md#act-for-a-person). Use `connector.choices` when the person must choose a target.

### Support pull requests

Declare `forge: true`, `per_source: true` and a binding whose fact names the repository. Include `repository_host` on each discovered source, such as `git.example.org` or `git.example.org:8443`. Keep the repository path in the binding fact. Set `repository_case_insensitive: true` only if the provider treats ASCII case differences as equivalent. A source without a host can route requests but cannot authorize pull requests.

The [owner’s choice in Settings → Delivery](../reference/cli-and-config.md#select-a-pull-request-connector) selects the installed program. The host checks the project link before publishing a Git branch and again for each operation. A connector receives no Git transport credentials. In a scoped exchange, use the optional `forge` purpose to issue the least access the operation needs for that source. Return a permissions refusal when a requested scope is unavailable. The host can then request a narrower observation. A scope request without that purpose is for a listener.

In forge mode, verify that the stable source ID still names the requested repository. Use the supplied token only for this operation. Report observations at one head and base. Leave unavailable facts unknown. Check the target before every change, leave matching values alone, and read back the result. The workflow decides which facts count as ready. Keep credentials, private errors and provider payloads out of the reply. The host asks the program to release the grant when the operation ends.

The host sets `YUNTA_CONNECTOR_LISTENER` from the source’s grants. In `pull_requests` mode, verify notices without a repository API token. This listener cannot read runs or accept work. In `work` mode, accept incoming requests only. In `both` mode, keep the two paths separate. The host checks the project grant when it receives a notice and again when it processes the refresh.

A managed repository listener can ask the host to refresh a pull request even when the run starts outside that connection. After verifying the delivery, call `connector.pull_request_changed` on the listener's private RPC connection. Send the published web address and number for each pull request in the delivery.

```json
{"pull_requests":{"https://forge.example/acme/shop/pull/42":42}}
```

The host acknowledges receipt without disclosing which runs match. It checks the listener, project link and selected forge before reading fresh evidence. The listener cannot report a verdict or read the run through this method. Leave polling enabled to cover missed deliveries or a daemon restart.

## Distribute a package

Give the operator the two files, the intended platform, requested access and a verifiable release source. The operator can approve the same package on multiple hosts with different absolute paths. Review each update before installation. See [Approve private packages](connector-administration.md#approve-private-packages) for the update and removal sequence.
