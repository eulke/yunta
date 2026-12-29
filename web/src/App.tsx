import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { ErrorBoundary } from "./components/StateNotice";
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
    <ErrorBoundary
      onReset={() => {
        void queryClient.invalidateQueries();
      }}
    >
      <QueryClientProvider client={queryClient}>
        <ThemeProvider>
          <ActiveProjectProvider>
            <RealtimeProvider>
              <RouterProvider router={router} />
            </RealtimeProvider>
          </ActiveProjectProvider>
        </ThemeProvider>
      </QueryClientProvider>
    </ErrorBoundary>
  );
}
