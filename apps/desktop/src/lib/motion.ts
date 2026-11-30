import { useReducedMotion } from "motion/react";
import type { Transition } from "motion/react";
import type { ReducedMotionMode } from "@zing/protocol";

/**
 * Canonical Liquid Motion curves (`docs/DESIGN_SYSTEM.md` §4.1).
 * Strictly compositor-only properties (`transform` and `opacity`).
 */
export const springSnappy: Transition = {
  type: "spring",
  stiffness: 520,
  damping: 38,
  mass: 0.8,
};

export const springSilk: Transition = {
  type: "spring",
  stiffness: 360,
  damping: 34,
  mass: 1.0,
};

export const springDrop: Transition = {
  type: "spring",
  stiffness: 440,
  damping: 26,
  mass: 0.7,
};

export const easeExit: Transition = {
  duration: 0.12,
  ease: [0.32, 0, 0.67, 0],
};

export const instantFade: Transition = {
  duration: 0.08,
  ease: "linear",
};

export function resolveReducedMotion(
  preference: ReducedMotionMode | string,
  osPrefersReduced: boolean
): boolean {
  if (preference === "always") return true;
  if (preference === "never") return false;
  return osPrefersReduced;
}

export function useZingMotion(preference: ReducedMotionMode | string = "system") {
  const osReduced = Boolean(useReducedMotion());
  const reduced = resolveReducedMotion(preference, osReduced);
  return {
    reduced,
    snappy: reduced ? instantFade : springSnappy,
    silk: reduced ? instantFade : springSilk,
    drop: reduced ? instantFade : springDrop,
    exit: reduced ? instantFade : easeExit,
  };
}
