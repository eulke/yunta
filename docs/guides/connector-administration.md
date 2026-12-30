# Run connectors on a shared host

[Settings → Connectors](bridges.md#install-a-connector-in-settings) installs a program on the computer that runs Yunta. A server administrator installs it once. An organization owner connects one or more accounts and chooses who can use or change each connection. Each connection has its own credentials, links and webhook status.

Use a local session or HTTPS. The daemon account runs these programs outside the workflow sandbox. Keep its program directory, identity files and credential stores out of repositories and agent mounts.

## Prepare the host

1. Choose a trusted release source. For public releases, install an authenticated GitHub CLI on the host. For a private mirror, provision independent [archive pins](#verify-an-installation).
2. Choose an owner for each account. The standalone scope covers the host outside organizations. An organization uses its exact Yunta organization ID. Give it a separate workload identity and secret store.
3. Set `YUNTA_CONNECTOR_STORES` to the absolute path of a private JSON file owned by the daemon account or root. Use mode `0600`. Restart the daemon to read the configuration. An explicit file replaces the desktop defaults. An absent owner has no store.
4. In **Settings → Connection & access → Server policy → Connector policy**, select the permitted connectors and credential stores. Sign the policy. An owner can connect an account only when both the policy and the host allow it.
5. Set `YUNTA_PUBLIC_URL` to the public HTTPS origin, for example `https://yunta.example.com`. Keep Settings open during authorization. Exclude callback query strings and request bodies from reverse proxy logs.

For a local host, forward only `/connectors/callback` and the exact webhook paths shown in **Webhooks** to the loopback service. Keep the rest of the local web interface private. The proxy terminates TLS and replaces any incoming `X-Forwarded-Proto` with `https`. The local webhook endpoint accepts this header only from a trusted loopback proxy. Each connector checks the provider signature. See [reverse proxies](server.md) for proxy trust settings.

A standalone desktop uses Keychain on macOS or Secret Service on Linux. Linux needs an unlocked session collection and `/usr/bin/secret-tool`. Yunta stores a separate data key for each credential generation and writes authenticated ciphertext under `<data_dir>/connector-secrets`. A server needs explicit storage. Yunta refuses a save if it cannot protect the credentials.

## Configure the store

This host uses a private Vault for one organization and a managed encryption key for another. The deployment name stays the same across restarts and replicas. Choose a different name for each deployment. Replace the example organization IDs, paths and cloud identifiers with your own.

```json
{
  "deployment": "engineering-west",
  "organizations": {
    "org-a": {
      "kind": "vault",
      "executable": "/opt/secure/bin/vault",
      "home": "/run/yunta/org-a",
      "address": "https://vault.example.com",
      "mount": "connectors",
      "ca_certificate": "/etc/yunta/vault-ca.pem"
    },
    "org-b": {
      "kind": "aws_kms",
      "executable": "/opt/secure/bin/aws",
      "home": "/run/yunta/org-b",
      "region": "us-west-2",
      "role_arn": "arn:aws:iam::123456789012:role/org-b",
      "key_id": "arn:aws:kms:us-west-2:123456789012:key/22222222-2222-2222-2222-222222222222",
      "directory": "/srv/yunta-envelopes/org-b"
    }
  }
}
```

Use the top-level `standalone` field for accounts outside organizations. It takes one store object. The native macOS store is `{"kind":"keychain"}`. For Linux use `{"kind":"secret_service","executable":"/usr/bin/secret-tool"}`.

For each cloud store, supply an absolute `executable` and a separate private `home` directory with mode `0700`. The daemon starts the tool with an isolated environment. Use service identities that renew unattended and disable history, debug logging and shell tracing. Keep identity caches and short-lived sign-in files on private, memory-backed storage. Never put a token, password or private key in the JSON file.

### HashiCorp Vault

Use a [versioned KV mount](https://developer.hashicorp.com/vault/docs/commands/kv/put) and an HTTPS origin without a path or user information. For a private certificate authority, supply an absolute `ca_certificate` path to a trusted PEM file. Use a regular file owned by root or the daemon account without group or public write access. Omit this field to use the CLI trust roots. [Vault Agent](https://developer.hashicorp.com/vault/docs/agent-and-proxy/autoauth/sinks/file) can renew the identity at `<home>/.vault-token`.

Allow read, create and update on `<mount>/data/<owner-prefix>*` and delete on `<mount>/metadata/<owner-prefix>*`. Each write creates a new name. Removing a generation deletes its metadata and versions.

### AWS

Both AWS stores require `region`, the full ARN of a symmetric KMS key in `key_id` and a `role_arn`. Mount a rotating [web identity token](https://docs.aws.amazon.com/cli/latest/userguide/cli-configure-envvars.html) at `<home>/token`. Grant the role `kms:GenerateDataKey` and `kms:Decrypt` on the chosen key.

- For `aws_kms`, create the private `directory` in the example with mode `0700`. The directory holds encrypted envelopes and wrapped data keys. Limit the `YuntaConnector` encryption context to the owner's prefix. Replicas use the same absolute path on persistent storage that supports atomic creation without replacement.
- For `aws_secrets_manager`, omit `directory`. Allow [creation](https://docs.aws.amazon.com/secretsmanager/latest/apireference/API_CreateSecret.html), reading and deletion of secrets under the owner's prefix. Secrets Manager holds the grant.

### Azure and Google Cloud

- For `azure_key_vault`, supply the vault name as `vault` and the subscription ID as `subscription`. [Sign in with a managed identity](https://learn.microsoft.com/en-us/cli/azure/authenticate-azure-cli-managed-identity) using `AZURE_CONFIG_DIR=<home>/.azure` as the daemon account. Grant secret get, set and delete in that owner's vault.
- For `google_secret_manager`, set `project` to a dedicated project ID. Put the external account configuration for [workload identity federation](https://cloud.google.com/iam/docs/workload-identity-federation) in `<home>/workload.json`. Allow secret creation and deletion and version add, list and access. Each generation uses its own secret.

### Scope the workload identity

Yunta derives an owner prefix from the deployment and organization ID. Use this calculation for name-based policies. For standalone, replace `"org-a"` with Python `None`.

```python
import hashlib
import json

owner = json.dumps(["engineering-west", "org-a"], separators=(",", ":"), ensure_ascii=False)
print("yunta-" + hashlib.sha256(owner.encode()).hexdigest()[:32] + "-")
```

## Verify an installation

Without a pin file, the host verifies the archive with [GitHub attestations](https://cli.github.com/manual/gh_attestation_verify). It checks the Yunta release workflow, the main branch and the commit named by the release tag before running the program. Set `YUNTA_CONNECTOR_GH` to the absolute path of a trusted GitHub CLI if the host does not find it in a standard location.

For a mirror or an offline deployment, set `YUNTA_CONNECTOR_TRUST` to an absolute path outside the mirror. Provision this file separately from the archives. Each line contains the SHA-256 digest of one compressed archive, two spaces and the exact filename for the platform and release. On a trusted build host, run `shasum -a 256 yunta-bridge-*.tar.gz` from the release directory and distribute the result over your trusted configuration channel. Use a regular file with a single hard link and owner-only write access. A configured pin file takes precedence. Missing, duplicate or incorrect pins stop installation.

The host records the digest of the installed executable and verifies the bytes it runs. If verification fails, restore the trusted program before reconnecting. An externally managed bridge stays under its operator's control.

## Approve private packages

To include an external connector, review the [program and manifest](writing-connectors.md) as code that runs under the daemon account. Settings only renders declared fields. The installed program can access the host and the registrations you authorize for it. Use a dedicated restricted host identity and accept only trusted authors.

1. Check the source or verify the publisher's release through an independent channel. Put the package outside working repositories in a directory the daemon can read. Include its interpreter or dependencies in your review.
2. Generate a candidate with `yunta bridge catalog --publisher 'Example Labs' /opt/connectors/beacon`. The command accepts multiple directories from the same publisher. For different publishers, combine their entries under the same [catalog](../../crates/protocol/schemas/connector-catalog.json). Review each pair of digests. The publisher label comes from this file.
3. Keep the approved file outside every package directory. Use a regular file with mode `0600`, one hard link and an owner of root or the daemon account. Allow only administrators to change the file or its parent directory. Set `YUNTA_CONNECTOR_CATALOG` to its absolute path before starting the daemon. On a cluster, use the same approvals on each host. Local directory paths can differ.
4. Restart the daemon. Settings lists the approved cards next to the built-in catalog. The host checks each manifest at startup. An invalid entry prevents startup. Installation checks the program digest and its reported name and release before replacing an installed copy. The organization policy still limits which connectors can run.

To replace a package or change its credited publisher, revoke its connections and uninstall the program while the original approval is active. Review the replacement and restart with the updated catalog. If you replace the entry too early, restore the matching package and approval to finish revocation. Removing the catalog entry alone leaves the stored authorizations in place.

## Control and audit access

**Connection access** separates the people who can request work, edit links, manage the connection, replace credentials and approve changes. Use a person, a group such as `group:operations` or a team such as `team:payments`. A person also needs a linked external account and permission to run work in each project. Restrict **All projects** with **Require specific projects or teams**.

**Require approval from another person** pauses the connection during review. Managers can edit the connector's preferences. A current approver checks the destinations, preferences and any proposed access changes. The requester cannot approve. A proposed approver receives no new rights during review. **Reconnect after (days)** limits the age of the authorization even when automatic token renewal succeeds.

Use `audit.export` to examine the actor, action, provider, organization, connection, revision and outcome. Yunta omits credentials and consent codes. Protect audit exports and backups because they identify people, accounts and projects.

## Recover and retire

A renewal stores a new generation and reads it back before switching to it. The active server journals the pending operation so a restart can recover a completed write. If the result of a one-use refresh is uncertain, reconnect the account. Keep the deployment identity, store destination and key binding stable. After a restore, the control database needs its matching secrets or encrypted envelopes and access to their keys.

**Suspend** stops new requests and listeners. **Revoke connection** stops access first, then retires credentials. A provider or store outage can leave revocation pending. Restore access to the store and the verified connector so Yunta can finish. Provider retention policies and backups can outlive deletion. To end the provider relationship, remove webhooks, uninstall the app or revoke the service account credentials at the provider. **Uninstall** removes the shared program after all connections and pending retirements clear.
