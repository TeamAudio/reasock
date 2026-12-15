// Compiled with `tsc -p test/tsconfig.json`; never run. Each @ts-expect-error
// must be an error, or the build fails, so this pins the typed API.
import { connect, mirrorSelection, type ItemsPage, type Transport } from "../src/index.js";

async function usage() {
  const reasock = await connect({ name: "types", reconnect: true });

  const page: ItemsPage = await reasock.call("items.list", { limit: 5, track: "{GUID}" });
  page.items[0]?.path satisfies string | null | undefined;
  await reasock.call("project.get");
  await reasock.call("action.run", { command: 40044 });
  await reasock.call("action.run", { command: "_SWS_ABOUT" });

  const { id } = await reasock.call("project.get");
  const lease = await reasock.call("audition.open", { project: id, trackGuid: "{GUID}" });
  lease.generation satisfies number;
  lease.preventsAnticipativeFx satisfies boolean;
  const played = await reasock.call("audition.play", {
    session: lease.session, generation: 1, path: "/a.wav", startSec: 0, endSec: 1, loop: true, gain: 0.5,
  });
  played.positionSec satisfies number;
  // @ts-expect-error loop is required
  await reasock.call("audition.play", { session: lease.session, generation: 2, path: "/a.wav", startSec: 0, endSec: 1, gain: 1 });
  await reasock.call("audition.seek", { session: lease.session, generation: 1, positionSec: 0.5 });
  await reasock.call("audition.stop", { session: lease.session, generation: 1 });
  await reasock.call("audition.showChain", { session: lease.session });
  const inserted = await reasock.call("items.insert", {
    files: [{ path: "/a.wav" }], track: "{GUID}", copyAuditionFx: { session: lease.session, revision: lease.revision },
  });
  inserted.copiedFxCount satisfies number | null | undefined;
  await reasock.call("audition.close", { session: lease.session });
  reasock.on("audition.stateChanged", (change) => change.state satisfies "playing" | "stopped" | "invalidated");
  reasock.on("audition.positionChanged", (change) => change.positionSec satisfies number);

  // @ts-expect-error unknown method
  await reasock.call("items.nope");
  // @ts-expect-error takes.list requires { item }
  await reasock.call("takes.list");
  // @ts-expect-error limit is a number
  await reasock.call("items.list", { limit: "5" });
  // @ts-expect-error unknown param
  await reasock.call("items.list", { colour: "red" });

  reasock.on("transport.changed", (state: Transport) => state.playing satisfies boolean);
  reasock.on("items.selectionChanged", (change) => change.items?.[0]?.guid satisfies string | undefined);
  // @ts-expect-error unknown notification
  reasock.on("items.nope", () => {});

  await reasock.subscribe("transport.changed", { event: "items.selectionChanged", options: { include: "all", limit: 50 } });
  // @ts-expect-error unknown event
  await reasock.subscribe("items.nope");
  // @ts-expect-error include is "none" | "changed" | "all"
  await reasock.subscribe({ event: "items.selectionChanged", options: { include: "some" } });

  const items = await mirrorSelection(reasock, "items");
  // @ts-expect-error fields are camelCase
  items.entries.get("{GUID}")?.take_count;
  const item = items.entries.get("{GUID}");
  item?.takeCount satisfies number | undefined;

  await reasock.registerAction("hello", "Hello", (params) => params.context.selectedItems.length);
}
void usage;
