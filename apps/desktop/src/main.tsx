import React, { Suspense } from "react";
import ReactDOM from "react-dom/client";
import "@fontsource-variable/inter";
import "@fontsource-variable/jetbrains-mono";
import "./styles/index.css";
import { App } from "./App";
import { ErrorBoundary } from "./components/ErrorBoundary";

const LazyDropBasketApp = React.lazy(() =>
  import("./basket/DropBasketApp").then((m) => ({ default: m.DropBasketApp }))
);
const isBasketWindow = window.location.hash === "#basket";

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <ErrorBoundary compact={isBasketWindow}>
      {isBasketWindow ? (
        <Suspense fallback={null}>
          <LazyDropBasketApp />
        </Suspense>
      ) : (
        <App />
      )}
    </ErrorBoundary>
  </React.StrictMode>
);
