import { describe, expect, it } from "vitest";
import {
  clampListenPortOnBlur,
  clampRatioLimitOnBlur,
  clampTimeLimitOnBlur,
  parseListenPortDraft,
  parseRatioLimitDraft,
  parseTimeLimitDraft,
} from "../lib/numericDraft";

describe("AUD-059 numeric draft helpers", () => {
  it("allows digit-by-digit typing of listen port 6881 without snapping back", () => {
    expect(parseListenPortDraft("6")).toBeUndefined();
    expect(parseListenPortDraft("68")).toBeUndefined();
    expect(parseListenPortDraft("688")).toBeUndefined();
    expect(parseListenPortDraft("6881")).toBe(6881);
    expect(clampListenPortOnBlur("500")).toEqual({ value: 1024, text: "1024" });
    expect(clampListenPortOnBlur("0")).toEqual({ value: null, text: "0" });
  });

  it("allows intermediate decimal ratio and time drafts before clamping on blur", () => {
    expect(parseRatioLimitDraft("1")).toBe(100);
    expect(parseRatioLimitDraft("1.")).toBe(100);
    expect(parseRatioLimitDraft("1.5")).toBe(150);
    expect(parseRatioLimitDraft("0")).toBeUndefined();
    expect(clampRatioLimitOnBlur("0.01", 100)).toEqual({ percent: 10, text: "0.1" });

    expect(parseTimeLimitDraft("1")).toBeUndefined();
    expect(parseTimeLimitDraft("12")).toBeUndefined();
    expect(parseTimeLimitDraft("120")).toBe(120);
    expect(clampTimeLimitOnBlur("15", 3600)).toEqual({ secs: 60, text: "60" });
  });
});
