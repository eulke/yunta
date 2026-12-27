import { Link2, Plus } from "lucide-react";
import { useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner } from "../../components/StateNotice";
import { Button, ModalDialog, TonePill } from "../../components/ui";
import { bridgeChoice, isBridgeName, NAMED_BY_HAND, sourceTitle } from "../../lib/bridges";
import { isOneLine } from "../../lib/names";
import type { AccountLink, BridgeField, KnownBridge } from "../../protocol/generated";
import { useAccountLinkMutations, useAccountLinks, useBridges } from "../../protocol/queries";
import { FORM_FIELD_CLASS, FORM_HINT_CLASS, FORM_LABEL_CLASS } from "../workspace/workspaceForms";

/** Whose accounts in other tools are whose, for an administrator of the whole server. */
export function LinkedAccounts() {
  const bridges = useBridges();
  const links = useAccountLinks();
  const [linking, setLinking] = useState(false);
  const [unlinking, setUnlinking] = useState<AccountLink | null>(null);

  if (bridges.isLoading || links.isLoading) return null;
  const known = bridges.data?.items ?? [];
  const linked = links.data?.items ?? [];
  const unread = bridges.isError || links.isError;

  return (
    <section aria-label="Linked accounts" className="space-y-4">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <div className="flex items-center gap-2">
            <Link2 className="h-4 w-4 text-ink-muted" aria-hidden="true" />
            <h2 className="text-title2 text-ink-primary">Linked accounts</h2>
          </div>
          <p className="mt-1 text-body text-ink-muted">
            {unread || known.length > 0 || linked.length > 0 ? (
              "A request from a linked account is that person's, with their access."
            ) : (
              <>
                To take requests from another tool, connect its bridge with{" "}
                <code className="font-mono text-code">yunta bridge install &lt;name&gt;</code> and{" "}
                <code className="font-mono text-code">yunta bridge &lt;name&gt;</code>.
              </>
            )}
          </p>
        </div>
        {known.length > 0 || linked.length > 0 ? (
          <Button variant="secondary" size="sm" onClick={() => setLinking(true)}>
            <Plus className="h-3.5 w-3.5" />
            Link account
          </Button>
        ) : null}
      </div>

      {bridges.isError ? (
        <ErrorBanner error={bridges.error} onRetry={() => void bridges.refetch()} />
      ) : null}
      {links.isError ? (
        <ErrorBanner error={links.error} onRetry={() => void links.refetch()} />
      ) : null}

      {linked.length > 0 ? (
        <ul className="divide-y divide-border-subtle border-y border-border-subtle">
          {linked.map((link) => (
            <li
              key={JSON.stringify([link.bridge, link.account])}
              className="flex flex-wrap items-center justify-between gap-3 py-2.5"
            >
              <div className="flex min-w-0 flex-wrap items-center gap-2">
                <span className="text-label text-ink-primary break-all">{link.subject}</span>
                <TonePill tone="neutral">{sourceTitle(link.bridge, known)}</TonePill>
                <span className="font-mono text-caption text-ink-muted break-all">
                  {link.account}
                </span>
              </div>
              <Button
                size="sm"
                variant="ghost"
                aria-label={`Unlink ${link.account}`}
                onClick={() => setUnlinking(link)}
              >
                Unlink
              </Button>
            </li>
          ))}
        </ul>
      ) : null}

      {linking ? <LinkAccountModal bridges={known} onClose={() => setLinking(false)} /> : null}
      {unlinking ? (
        <UnlinkAccountModal link={unlinking} bridges={known} onClose={() => setUnlinking(null)} />
      ) : null}
    </section>
  );
}

const ANY_ACCOUNT: BridgeField = {
  title: "Account",
  example: "",
  hint: "Written as the bridge writes it.",
};

function LinkAccountModal({
  bridges,
  onClose,
}: {
  bridges: readonly KnownBridge[];
  onClose: () => void;
}) {
  // A bridge that says nothing of accounts acts for nobody.
  const offered = bridges.filter(({ account }) => account != null);
  const { link } = useAccountLinkMutations();
  const [picked, setPicked] = useState(offered[0]?.name ?? NAMED_BY_HAND);
  const [typed, setTyped] = useState("");
  const [account, setAccount] = useState("");
  const [subject, setSubject] = useState("");

  const named = picked === NAMED_BY_HAND;
  const bridge = named ? typed.trim() : picked;
  const field = bridges.find(({ name }) => name === bridge)?.account ?? ANY_ACCOUNT;
  const person = subject.trim();
  const isGroup = /^(group|team):/.test(person);
  const valid = isBridgeName(bridge) && isOneLine(account.trim()) && isOneLine(person) && !isGroup;
  const busy = link.isPending;

  return (
    <ModalDialog
      open
      onOpenChange={onClose}
      maxWidthClass="max-w-[36rem]"
      title="Link account"
      description="Say which person an account in another tool belongs to."
      dismissDisabled={busy}
      footer={
        <>
          <Button variant="secondary" onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          <Button
            variant="primary"
            type="submit"
            form="link-account-form"
            disabled={!valid || busy}
          >
            {busy ? "Linking…" : "Link account"}
          </Button>
        </>
      }
    >
      <form
        id="link-account-form"
        className="space-y-4"
        onSubmit={(event) => {
          event.preventDefault();
          if (!valid || busy) return;
          link.mutate(
            { bridge, account: account.trim(), subject: person },
            { onSuccess: () => onClose() },
          );
        }}
      >
        <label className={FORM_LABEL_CLASS}>
          <span>Bridge</span>
          <select
            className={FORM_FIELD_CLASS}
            disabled={busy}
            value={picked}
            onChange={(e) => setPicked(e.target.value)}
          >
            {offered.map((choice) => (
              <option key={choice.name} value={choice.name}>
                {bridgeChoice(choice, bridges)}
              </option>
            ))}
            <option value={NAMED_BY_HAND}>Another bridge…</option>
          </select>
        </label>
        {named ? (
          <label className={FORM_LABEL_CLASS}>
            <span>Name of the bridge</span>
            <input
              className={FORM_FIELD_CLASS}
              required
              disabled={busy}
              maxLength={48}
              placeholder="tracker"
              value={typed}
              onChange={(e) => setTyped(e.target.value)}
            />
          </label>
        ) : null}
        <div className="space-y-1">
          <label className={FORM_LABEL_CLASS}>
            <span>{field.title}</span>
            <input
              className={FORM_FIELD_CLASS}
              required
              disabled={busy}
              placeholder={field.example}
              value={account}
              onChange={(e) => setAccount(e.target.value)}
            />
          </label>
          {field.hint ? <p className={FORM_HINT_CLASS}>{field.hint}</p> : null}
        </div>
        <div className="space-y-1">
          <label className={FORM_LABEL_CLASS}>
            <span>Person</span>
            <input
              className={FORM_FIELD_CLASS}
              required
              disabled={busy}
              placeholder="alice"
              value={subject}
              onChange={(e) => setSubject(e.target.value)}
            />
          </label>
          {isGroup ? (
            <p role="alert" className="text-label text-tone-danger-fg">
              An account belongs to one person, not to a group or a team.
            </p>
          ) : null}
        </div>
        {link.isError ? <ErrorBanner error={link.error} /> : null}
      </form>
    </ModalDialog>
  );
}

function UnlinkAccountModal({
  link,
  bridges,
  onClose,
}: {
  link: AccountLink;
  bridges: readonly KnownBridge[];
  onClose: () => void;
}) {
  const { unlink } = useAccountLinkMutations();
  return (
    <ConfirmModal
      open
      onOpenChange={onClose}
      title="Unlink account?"
      description={`${link.account} of ${sourceTitle(link.bridge, bridges)} stops acting for ${link.subject}.`}
      confirmLabel="Unlink account"
      confirmTone="danger"
      busy={unlink.isPending}
      onConfirm={() => unlink.mutate(link, { onSuccess: () => onClose() })}
    >
      {unlink.isError ? <ErrorBanner error={unlink.error} /> : null}
    </ConfirmModal>
  );
}
