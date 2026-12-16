import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { ActiveProjectProvider } from "./lib/project";
import { ThemeProvider } from "./lib/theme";
import { isUnauthenticatedError } from "./protocol/client";
import { RealtimeProvider } from "./protocol/queries";
import { router } from "./routes/router";

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      refetchOnWindowFocus: false,
      retry: (failureCount, error) => !isUnauthenticatedError(error) && failureCount < 1,
    },
  },
});

export function App() {
  return (
    <QueryClientProvider client={queryClient}>
      <ThemeProvider>
        <ActiveProjectProvider>
          <RealtimeProvider>
            <RouterProvider router={router} />
          </RealtimeProvider>
        </ActiveProjectProvider>
      </ThemeProvider>
    </QueryClientProvider>
  );
}
