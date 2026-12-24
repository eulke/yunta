import { lazyRouteComponent } from "@tanstack/react-router";

/**
 * The run's page, whose code loads apart from the first page. `preload` loads it ahead, and then
 * it paints in the same frame the route changes, with no fallback in between: a screen that
 * becomes the run's page needs that for the browser to carry its parts across.
 */
export const RunPage = lazyRouteComponent(() => import("./RunDetailPage"), "RunDetailPage");

/** The id of the field a person writes to an agent in, on the run's page. */
export const MESSAGE_FIELD = "run-message";
