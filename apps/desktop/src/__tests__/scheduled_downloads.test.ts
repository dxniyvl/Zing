import { describe, expect, it } from "vitest";
import {
  defaultScheduledDateTime,
  formatLocalDateInput,
  formatLocalTimeInput,
  isValidScheduledDownloadUrl,
  parseLocalDateTimeMs,
  parseOptionalSpeedLimitKbps,
} from "../lib/scheduler";

describe("Scheduled Download UI Helpers", () => {
  it("validates supported protocols and rejects empty or unsafe schemes", () => {
    expect(isValidScheduledDownloadUrl("")).toBe(false);
    expect(isValidScheduledDownloadUrl("   ")).toBe(false);
    expect(isValidScheduledDownloadUrl("not a url")).toBe(false);
    expect(isValidScheduledDownloadUrl("file:///C:/test.txt")).toBe(false);
    expect(isValidScheduledDownloadUrl("javascript:alert(1)")).toBe(false);
    expect(isValidScheduledDownloadUrl("http://")).toBe(false);

    expect(isValidScheduledDownloadUrl("https://example.com/archive.zip")).toBe(true);
    expect(isValidScheduledDownloadUrl("  http://localhost:8080/file.bin  ")).toBe(true);
    expect(isValidScheduledDownloadUrl("ftp://ftp.example.com/pub/data.tar.gz")).toBe(true);
    expect(isValidScheduledDownloadUrl("ftps://files.example.com/a.iso")).toBe(true);
    expect(isValidScheduledDownloadUrl("magnet:?xt=urn:btih:0123456789abcdef")).toBe(true);
  });

  it("resolves local YYYY-MM-DD and HH:MM strings to local epoch ms accurately", () => {
    const ms = parseLocalDateTimeMs("2030-07-15", "14:35");
    expect(ms).not.toBeNull();
    const expected = new Date(2030, 6, 15, 14, 35, 0, 0).getTime();
    expect(ms).toBe(expected);

    expect(parseLocalDateTimeMs("2030-02-31", "10:00")).toBeNull();
    expect(parseLocalDateTimeMs("2030-07-15", "25:00")).toBeNull();
    expect(parseLocalDateTimeMs("", "10:00")).toBeNull();
  });

  it("formats default future local date/time cleanly", () => {
    const base = new Date(2030, 4, 10, 9, 15, 42, 500);
    expect(formatLocalDateInput(base)).toBe("2030-05-10");
    expect(formatLocalTimeInput(base)).toBe("09:15");
    const def = defaultScheduledDateTime(base);
    expect(def.date).toBe("2030-05-10");
    expect(def.time).toBe("10:15");
  });

  it("parses optional KB/s speed limit values cleanly", () => {
    expect(parseOptionalSpeedLimitKbps("")).toEqual({ ok: true, bps: null });
    expect(parseOptionalSpeedLimitKbps("   ")).toEqual({ ok: true, bps: null });
    expect(parseOptionalSpeedLimitKbps("256")).toEqual({ ok: true, bps: 262144 });
    expect(parseOptionalSpeedLimitKbps("0")).toEqual({ ok: false });
    expect(parseOptionalSpeedLimitKbps("-10")).toEqual({ ok: false });
    expect(parseOptionalSpeedLimitKbps("abc")).toEqual({ ok: false });
  });
});
