import { Link, useRouterState } from "@tanstack/react-router";
import {
  Activity,
  BookOpen,
  Boxes,
  Cpu,
  GitBranch,
  GraduationCap,
  Inbox,
  Keyboard,
  Layers,
  MoreHorizontal,
  PackageCheck,
  Server,
  Settings,
  SunMoon,
  Workflow,
} from "lucide-react";
import { DropdownMenu } from "radix-ui";
import { casesCard } from "../features/inbox/inbox";
import { type Breakdown, sentenceOf, totalOf } from "../lib/breakdown";
import { useTheme } from "../lib/theme";
import { grouped } from "../lib/words";
import { WithCard } from "./count/CountCard";

export const deliveryTabs = [
  ["queue", "Merge Queue"],
  ["items", "Work items"],
  ["initiatives", "Initiatives"],
] as const;

// Runs and Delivery share a URL for saved links, but each owns its own navigation state.
export const primary = [
  { label: "Inbox", icon: Inbox, link: { to: "/inbox" } },
  { label: "Runs", icon: GitBranch, link: { to: "/work" } },
  { label: "Workflows", icon: Workflow, link: { to: "/editor" } },
  { label: "Delivery", icon: PackageCheck, link: { to: "/work", search: { tab: "queue" } } },
  { label: "Health", icon: Activity, link: { to: "/health" } },
] as const;

export const workspaceLinks = [
  { label: "Knowledge", icon: BookOpen, link: { to: "/knowledge" } },
  { label: "Workspace overview", icon: Layers, link: { to: "/workspace" } },
] as const;

export const systemLinks = [
  { label: "Providers", icon: Cpu, link: { to: "/providers" } },
  { label: "Packs", icon: Boxes, link: { to: "/packs" } },
  { label: "Daemon", icon: Server, link: { to: "/daemon" } },
] as const;
export const preferences = {
  label: "Settings",
  icon: Settings,
  link: { to: "/settings/$scope", params: { scope: "projects" } },
} as const;

type Destination =
  (typeof primary | typeof workspaceLinks | typeof systemLinks)[number] | typeof preferences;

function useSection() {
  return useRouterState({
    select: ({ location: { pathname, search } }) => {
      if (pathname === "/work") {
        const tab = "tab" in search ? search.tab : undefined;
        return deliveryTabs.some(([key]) => key === tab) ? "Delivery" : "Runs";
      }
      if (pathname.startsWith("/runs/")) return "Runs";
      if (pathname.startsWith("/editor/")) return "Workflows";
      if (pathname.startsWith("/settings/")) return preferences.label;
      return [...primary, ...workspaceLinks, ...systemLinks].find(
        ({ link }) => link.to === pathname,
      )?.label;
    },
  });
}

/** `needs` is what needs the reader, which the Inbox counts beside its name. */
export function SectionLinks({ mobile = false, needs }: { mobile?: boolean; needs: Breakdown }) {
  const current = useSection();
  const card = needs.length > 0 ? casesCard(needs) : null;
  return primary.map(({ label, icon: Icon, link }) => {
    if (mobile && label === "Health") return null;
    const active = label === current;
    const holds = label === "Inbox" ? card : null;
    return (
      <WithCard key={label} card={holds}>
        <Link
          {...link}
          activeOptions={{ exact: true }}
          aria-current={active ? "page" : undefined}
          className={
            mobile
              ? `relative flex min-h-11 flex-col justify-center items-center gap-1 rounded-sm py-1 text-[0.7rem] ${active ? "text-tone-accent-fg font-medium" : "text-ink-muted"}`
              : `inline-flex items-center gap-1.5 rounded-sm px-2.5 py-1.5 text-label transition-colors ${active ? "bg-tone-accent-bg/50 font-semibold text-tone-accent-fg" : "text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary"}`
          }
        >
          {mobile && <Icon className="size-[18px]" />}
          <span>{label}</span>
          {holds && (
            <>
              <span
                aria-hidden
                className={
                  mobile
                    ? "absolute top-0 left-[55%] rounded-full px-1 text-[10px] bg-tone-warning-bg text-tone-warning-fg"
                    : "font-mono text-caption text-tone-warning-fg tabular-nums"
                }
              >
                {grouped(totalOf(needs))}
              </span>
              <span className="sr-only">, {sentenceOf(holds)}</span>
            </>
          )}
        </Link>
      </WithCard>
    );
  });
}

const itemStyle =
  "flex min-h-11 lg:min-h-9 items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none data-highlighted:bg-ctrl-highlight cursor-pointer [&>svg]:size-4 [&>svg]:text-ink-muted";
const heading = "px-2.5 pt-2 pb-1 text-caption font-medium text-ink-muted";

export function MoreMenu({
  mobile = false,
  focus = false,
  onShortcuts,
}: {
  mobile?: boolean;
  focus?: boolean;
  onShortcuts: () => void;
}) {
  const { cycleTheme, theme } = useTheme();
  const current = useSection();
  const active =
    current && !primary.some((d) => d.label === current && !(mobile && current === "Health"));
  const entry = ({ label, icon: Icon, link }: Destination) => (
    <DropdownMenu.Item key={label} asChild>
      <Link
        {...link}
        activeOptions={{ exact: true }}
        aria-current={current === label ? "page" : undefined}
        className={`${itemStyle} aria-[current=page]:text-tone-accent-fg aria-[current=page]:font-medium`}
      >
        <Icon /> {label}
      </Link>
    </DropdownMenu.Item>
  );
  return (
    <DropdownMenu.Root>
      <DropdownMenu.Trigger asChild>
        <button
          type="button"
          aria-label={mobile ? "More" : "More destinations"}
          className={`${mobile ? "flex min-h-11 flex-col justify-center gap-1 py-1 text-[0.7rem]" : `${focus ? "inline-flex" : "hidden @min-[64rem]/shell:inline-flex"} gap-1 p-1.5 text-label hover:bg-ctrl-highlight`} items-center rounded-sm cursor-pointer ${active ? "text-tone-accent-fg font-medium" : "text-ink-muted"}`}
        >
          {!mobile && <span className="hidden @min-[80rem]/shell:inline">More</span>}
          <MoreHorizontal className={mobile ? "size-[18px]" : "size-4"} />
          {mobile && <span>More</span>}
        </button>
      </DropdownMenu.Trigger>
      <DropdownMenu.Portal>
        <DropdownMenu.Content
          side={mobile ? "top" : "bottom"}
          align="end"
          sideOffset={6}
          collisionPadding={8}
          className="z-50 w-60 max-w-[95vw] max-h-[var(--radix-dropdown-menu-content-available-height)] overflow-y-auto overscroll-contain rounded-md border border-border-default bg-surface-overlay p-1 shadow-md"
        >
          {focus && (
            <DropdownMenu.Group className="lg:hidden" aria-label="Primary">
              {primary.map(entry)}
              <DropdownMenu.Separator className="my-1 h-px bg-border-subtle" />
            </DropdownMenu.Group>
          )}
          <DropdownMenu.Label className={heading}>Workspace</DropdownMenu.Label>
          {mobile && primary.filter((d) => d.label === "Health").map(entry)}
          {workspaceLinks.map(entry)}
          <DropdownMenu.Separator className="my-1 h-px bg-border-subtle" />
          <DropdownMenu.Label className={heading}>System</DropdownMenu.Label>
          {systemLinks.map(entry)}
          <DropdownMenu.Separator className="my-1 h-px bg-border-subtle" />
          {entry(preferences)}
          <DropdownMenu.Item className={`${itemStyle} sm:hidden`} onSelect={cycleTheme}>
            <SunMoon /> Theme · {theme}
          </DropdownMenu.Item>
          <DropdownMenu.Item asChild>
            <Link
              to="/inbox"
              search={{ guide: "start" }}
              className={focus ? itemStyle : `${itemStyle} sm:hidden`}
            >
              <GraduationCap /> Getting started
            </Link>
          </DropdownMenu.Item>
          <DropdownMenu.Item onSelect={onShortcuts} className={itemStyle}>
            <Keyboard /> Keyboard shortcuts
          </DropdownMenu.Item>
        </DropdownMenu.Content>
      </DropdownMenu.Portal>
    </DropdownMenu.Root>
  );
}
