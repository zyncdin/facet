// A page belongs to the build of Facet that served it. When the daemon behind an open page is
// replaced by another build, the page loads itself again and becomes that build's page.

/** The build a script was served as: the `v` of its own address, or null when it has none. */
export function buildOf(address) {
  return new URL(address).searchParams.get("v");
}

/**
 * Whether a page of build `mine` should load itself again, now that the server says it is
 * build `served`. `renewedFor` is the build this tab last loaded itself again for: having done
 * so once for a build, it does not do so a second time, whatever page came back.
 */
export function isOutdated(mine, served, renewedFor) {
  if (!mine || !served || mine === served) return false;
  return renewedFor !== served;
}
