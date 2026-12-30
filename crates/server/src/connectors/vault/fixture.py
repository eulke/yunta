#!/usr/bin/python3
"""Check vendor CLI inputs and forward synthetic values to the test's memory store."""
import base64
import os
from pathlib import Path
import re
import socket
import sys


def flag(option):
    return args[args.index(option) + 1]


args = sys.argv[1:]
body = sys.stdin.buffer.read()
for value in args + list(os.environ.values()):
    assert "fixture-marker" not in value
    assert not body or body not in os.fsencode(value)
assert "YUNTA_CONNECTOR_STORES" not in os.environ
root = Path(sys.argv[0]).parent
if "yunta-connector" in args:
    name = args[-1]
    op = {"lookup": "get", "store": "put", "clear": "delete"}[args[0]]
    assert args[-2] == "yunta-connector"
    if op == "put":
        assert "--label=Yunta" in args and len(base64.b64decode(body)) == 32
    missing = ""
else:
    home = Path(os.environ["HOME"])
    assert home.parent == root and home.samefile(Path.cwd())
    kind = home.name
    if kind == "vault":
        assert os.environ["VAULT_ADDR"] == "https://vault.invalid"
        assert os.environ["VAULT_DISABLE_REDIRECTS"] == "true"
        assert "VAULT_SKIP_VERIFY" not in os.environ
        ca = home / "ca.pem"
        assert os.environ.get("VAULT_CACERT") == (str(ca) if ca.is_file() else None)
        assert args[0] == "kv" and "-mount=private" in args
        op = {"get": "get", "put": "put", "metadata": "delete"}[args[1]]
        if op == "put":
            assert args[-1] == "payload=-" and "-cas=0" in args
        elif op == "get":
            assert "-field=payload" in args
        else:
            assert args[2] == "delete"
        name = args[-2] if op == "put" else args[-1]
        missing = "No value found at private/data/" + name
    elif kind == "google_secret_manager":
        assert os.environ["CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE"] == str(home / "workload.json")
        assert flag("--project") == "private" and "--quiet" in args
        command = flag("secrets")
        if command == "create" and (home / "interrupted").exists():
            print("ERROR: (gcloud.secrets.create) ALREADY_EXISTS: secret exists", file=sys.stderr)
            sys.exit(1)
        if command == "create":
            assert not body
            sys.exit(0)
        if command == "versions" and flag("versions") == "list":
            assert "--limit=1" in args and "--format=value(name)" in args
            if (home / "occupied").exists():
                print("projects/private/secrets/example/versions/1")
            sys.exit(0)
        if command == "versions" and flag("versions") == "add":
            op, name = "put", flag("add")
        else:
            op = {"versions": "get", "delete": "delete"}[command]
            name = flag("--secret") if op == "get" else flag(command)
        if op == "get":
            assert flag("access") == "1"
        if op == "put":
            assert "--data-file=-" in args
        missing = "ERROR: (gcloud.secrets) NOT_FOUND: secret missing"
    elif kind == "azure_key_vault":
        assert os.environ["AZURE_CONFIG_DIR"] == str(home / ".azure")
        assert flag("--vault-name") == flag("--subscription") == "private"
        assert args[:2] == ["keyvault", "secret"] and "--value" not in args
        op = {"show": "get", "set": "put", "delete": "delete"}[args[2]]
        if op == "put":
            assert flag("--file") == "/dev/stdin"
        if op == "get":
            assert flag("--query") == "value" and flag("--output") == "tsv"
        name = flag("--name")
        missing = "ERROR: (SecretNotFound) secret missing"
    else:
        assert flag("--region") == "us-west-2" and flag("--output") == "text"
        assert os.environ["AWS_EC2_METADATA_DISABLED"] == "true"
        assert os.environ["AWS_ROLE_ARN"] == "arn:aws:iam::123456789012:role/yunta"
        assert os.environ["AWS_WEB_IDENTITY_TOKEN_FILE"] == str(home / "token")
        assert os.environ["AWS_ROLE_ARN"] not in args
        assert os.environ["AWS_CONFIG_FILE"] == os.environ["AWS_SHARED_CREDENTIALS_FILE"] == "/dev/null"
        key_id = "arn:aws:kms:us-west-2:123456789012:key/11111111-1111-1111-1111-111111111111"
        if kind == "aws_kms":
            assert flag("--key-id") == key_id
            context = flag("--encryption-context")
            assert context.startswith("YuntaConnector=yunta-")
            wrapped = b"wrapped:" + context.encode()
            plain = base64.b64encode(bytes(range(32)))
            if flag("kms") == "generate-data-key":
                assert flag("--key-spec") == "AES_256"
                assert flag("--query") == "[Plaintext,CiphertextBlob]"
                sys.stdout.buffer.write(plain + b"\t" + base64.b64encode(wrapped) + b"\n")
            else:
                assert flag("kms") == "decrypt" and flag("--query") == "Plaintext"
                assert flag("--ciphertext-blob") == "fileb:///dev/stdin" and body == wrapped
                sys.stdout.buffer.write(plain + b"\n")
            sys.exit(0)
        assert kind == "aws_secrets_manager"
        op = {"get-secret-value": "get", "create-secret": "put",
              "delete-secret": "delete"}[flag("secretsmanager")]
        if op == "put":
            assert flag("--secret-string") == "file:///dev/stdin" and flag("--kms-key-id") == key_id
        if op == "get":
            assert flag("--query") == "SecretString"
        name = flag("--name" if op == "put" else "--secret-id")
        missing = "An error occurred (ResourceNotFoundException) when calling the service"
        if op == "delete":
            missing = "An error occurred (InvalidRequestException) because it was marked for deletion."
    if op == "put":
        assert body.startswith((name + ":").encode())

assert re.fullmatch(r"yunta-[a-f0-9]{32}-[a-f0-9]{64}", name)
assert bool(body) == (op == "put")
with socket.socket(socket.AF_UNIX) as client:
    client.connect(sys.argv[0] + ".sock")
    client.sendall((op + "\n" + name + "\n").encode() + body)
    client.shutdown(socket.SHUT_WR)
    reply = client.makefile("rb").read()

if not reply:
    if missing:
        print(missing, file=sys.stderr)
    sys.exit(1)
if op == "get":
    sys.stdout.buffer.write(reply + b"\n")
