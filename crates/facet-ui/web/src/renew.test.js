import { expect, test } from "bun:test";
import { buildOf, isOutdated } from "./renew.js";

test("a script knows the build it was served as from its own address", () => {
  expect(buildOf("http://127.0.0.1:7421/assets/city.js?v=3f9a1c")).toBe("3f9a1c");
  expect(buildOf("http://127.0.0.1:7421/assets/city.js")).toBe(null);
});

test("a page of the build that serves it stays as it is", () => {
  expect(isOutdated("3f9a1c", "3f9a1c", null)).toBe(false);
});

test("a page left open loads itself again when the daemon behind it is another build", () => {
  expect(isOutdated("3f9a1c", "77b0e2", null)).toBe(true);
  // It did so before, for the build before this one: that does not count for the new one.
  expect(isOutdated("3f9a1c", "77b0e2", "3f9a1c")).toBe(true);
});

test("a page that came back as the old one does not load itself again for ever", () => {
  expect(isOutdated("3f9a1c", "77b0e2", "77b0e2")).toBe(false);
});

test("nothing is done when either side does not say which build it is", () => {
  // A script loaded without a build in its address, as in a test page.
  expect(isOutdated(null, "77b0e2", null)).toBe(false);
  // A daemon from before builds had names.
  expect(isOutdated("3f9a1c", undefined, null)).toBe(false);
});
