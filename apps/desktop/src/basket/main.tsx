import React from "react";
import ReactDOM from "react-dom/client";
import "@fontsource-variable/inter";
import "@fontsource-variable/jetbrains-mono";
import "../styles/index.css";
import { DropBasketApp } from "./DropBasketApp";
import { ErrorBoundary } from "../components/ErrorBoundary";

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <ErrorBoundary compact>
      <DropBasketApp />
    </ErrorBoundary>
  </React.StrictMode>
);
