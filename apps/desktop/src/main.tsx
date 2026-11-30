import React from "react";
import ReactDOM from "react-dom/client";
import "@fontsource-variable/inter";
import "@fontsource-variable/jetbrains-mono";
import "./styles/index.css";
import { App } from "./App";
import { DropBasketApp } from "./basket/DropBasketApp";
import { ErrorBoundary } from "./components/ErrorBoundary";

const isBasketWindow = window.location.hash === "#basket";

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <ErrorBoundary compact={isBasketWindow}>
      {isBasketWindow ? <DropBasketApp /> : <App />}
    </ErrorBoundary>
  </React.StrictMode>
);
