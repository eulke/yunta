import { Link } from "@tanstack/react-router";
import {
  Bot,
  Building2,
  ChevronDown,
  FolderGit2,
  GitPullRequest,
  Link2,
  Monitor,
  Palette,
  Plug,
  UserRound,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import { type SettingsScope, settingsSections } from "./sections";

const icons = {
  access: Monitor,
  appearance: Palette,
  person: UserRound,
  project: FolderGit2,
  execution: Bot,
  delivery: GitPullRequest,
  organization: Building2,
  connectors: Plug,
  accounts: Link2,
};

export function SettingsNavigation({
  scope,
  canLink,
  canManageOrganization,
  personal,
  blocked,
}: {
  scope: SettingsScope;
  canLink: boolean;
  canManageOrganization: boolean;
  personal: boolean;
  blocked: boolean;
}) {
  const [open, setOpen] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const leavingMenu = useRef(false);
  useEffect(() => {
    if (blocked || !leavingMenu.current) return;
    const frame = requestAnimationFrame(() => {
      leavingMenu.current = false;
      if (document.activeElement === document.body) trigger.current?.focus({ preventScroll: true });
    });
    return () => cancelAnimationFrame(frame);
  }, [blocked]);
  const links = (
    <nav aria-label="Settings" className="space-y-6">
      {settingsSections.map(({ group, links }) => (
        <section key={group}>
          <h2 className="mb-1.5 px-2.5 text-caption font-medium text-ink-muted">{group}</h2>
          {links.map(([key, label]) => {
            if (key === "person" && !personal) return null;
            if (key === "organization" && !canManageOrganization) return null;
            if (key === "accounts" && !canLink) return null;
            const Icon = icons[key];
            return (
              <Link
                key={key}
                to="/settings/$scope"
                params={{ scope: key }}
                aria-current={key === scope ? "page" : undefined}
                onClick={() => {
                  leavingMenu.current = open && key !== scope;
                  setOpen(false);
                }}
                className="my-0.5 flex min-h-11 min-[841px]:min-h-9.5 pointer-coarse:min-h-11 items-center gap-2.5 rounded-md px-2.5 text-body text-ink-body hover:bg-ctrl-highlight active:bg-ctrl-active aria-[current=page]:bg-tone-accent-bg aria-[current=page]:font-semibold aria-[current=page]:text-tone-accent-fg focus-visible:outline-2 focus-visible:outline-border-focus"
              >
                <Icon className="size-[17px] shrink-0" aria-hidden />
                {label}
              </Link>
            );
          })}
        </section>
      ))}
    </nav>
  );

  return (
    <>
      <div className="hidden min-[841px]:block sticky top-20 max-h-[calc(100dvh-6rem)] self-start overflow-y-auto p-0.5">
        {links}
      </div>
      <div className="min-[841px]:hidden -ml-2.5">
        <Button
          ref={trigger}
          size="sm"
          variant="ghost"
          aria-haspopup="dialog"
          onClick={() => {
            leavingMenu.current = false;
            setOpen(true);
          }}
        >
          Settings
          <ChevronDown className="size-4" aria-hidden />
        </Button>
        <ModalDialog
          open={open}
          onOpenChange={setOpen}
          title="Settings"
          maxWidthClass="max-w-[24rem]"
          onCloseAutoFocus={(event) => {
            if (leavingMenu.current) event.preventDefault();
          }}
        >
          {links}
        </ModalDialog>
      </div>
    </>
  );
}
