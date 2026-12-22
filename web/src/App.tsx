import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { StartDraftsProvider } from "./features/work/startRunForm";
import { ActiveProjectProvider } from "./lib/project";
import { ThemeProvider } from "./lib/theme";
import { isUnauthenticatedError } from "./protocol/client";
import { RealtimeProvider, watchWindowFocus } from "./protocol/queries";
import { router } from "./routes/router";

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      refetchOnWindowFocus: false,
      retry: (failureCount, error) => !isUnauthenticatedError(error) && failureCount < 1,
    },
  },
});
watchWindowFocus();

export function App() {
  return (
    <QueryClientProvider client={queryClient}>
      <ThemeProvider>
        <ActiveProjectProvider>
          <StartDraftsProvider>
            <RealtimeProvider>
              <RouterProvider router={router} />
            </RealtimeProvider>
          </StartDraftsProvider>
        </ActiveProjectProvider>
      </ThemeProvider>
    </QueryClientProvider>
  );
}
