/*
 * The REST API of the management agent. Failed requests throw an error whose message is the agent's
 * reason, e.g. why a sender could not be started, so that it can be shown to the user.
 */

async function request(
  url: string,
  init: { method: "GET" | "POST"; body?: unknown },
): Promise<Response> {
  const response = await fetch(url, {
    method: init.method,
    ...(init.body !== undefined && {
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(init.body),
    }),
  });
  if (!response.ok) {
    throw new Error((await response.text()) || response.statusText);
  }
  return response;
}

const post = (url: string, body?: unknown) =>
  request(url, { method: "POST", body });

export async function fetchAppName(): Promise<string> {
  const response = await request("/api/v1/backend/app-name", {
    method: "GET",
  });
  return await response.text();
}

/** An open source library the application or the web UI is built from. */
export type Library = {
  name: string;
  version: string;
  /** An SPDX expression, if the library declares one. */
  license: string | null;
  url: string;
  /** The licence files in the library's package, `text` is an index into the licence texts. */
  texts: { file: string; text: number }[];
  /** A page with the licence texts, for libraries that have one instead of `texts`. */
  textsUrl?: string;
};

export type AboutInfo = { version: string; libraries: Library[] };

/** The application's version and the libraries it is built from. */
export async function fetchAbout(): Promise<AboutInfo> {
  const response = await request("/api/v1/backend/about", { method: "GET" });
  return (await response.json()) as AboutInfo;
}

/** The licence texts the application's libraries refer to. */
export async function fetchLicenseTexts(): Promise<string[]> {
  const response = await request("/api/v1/backend/license-texts", {
    method: "GET",
  });
  return (await response.json()) as string[];
}

export async function stopVsc(): Promise<void> {
  await post("/api/v1/vsc/stop");
}

export async function startVsc(): Promise<void> {
  await post("/api/v1/vsc/start");
}

/** The ID in a `{ id }` response, as a string like in worterbuch keys. */
async function createdId(response: Response): Promise<string> {
  const { id } = (await response.json()) as { id: number };
  return String(id);
}

/** Creates the configuration of a new sender and returns its ID. */
export async function createSenderConfig(): Promise<string> {
  return createdId(await post("/api/v1/vsc/tx/create/config"));
}

/** Where the configuration of a new receiver comes from; none for a blank one. */
export type ReceiverSource =
  { sessionId: string } | { content: string } | { url: string };

/** Creates the configuration of a new receiver and returns its ID. */
export async function createReceiverConfig(
  source?: ReceiverSource,
): Promise<string> {
  return createdId(
    await post("/api/v1/vsc/rx/create/config", { sdp: source ?? null }),
  );
}

/** Starts the sender with the given ID. */
export async function createSender(id: number): Promise<void> {
  await post("/api/v1/vsc/tx/create", { id });
}

/** Starts the receiver with the given ID. */
export async function createReceiver(id: number): Promise<void> {
  await post("/api/v1/vsc/rx/create", { id });
}

export async function updateSender(id: number): Promise<void> {
  await post("/api/v1/vsc/tx/update", { id });
}

export async function updateReceiver(id: number): Promise<void> {
  await post("/api/v1/vsc/rx/update", { id });
}

/** Stops the sender with the given ID. */
export async function deleteSender(id: number): Promise<void> {
  await post("/api/v1/vsc/tx/delete", { id });
}

/** Stops the receiver with the given ID. */
export async function deleteReceiver(id: number): Promise<void> {
  await post("/api/v1/vsc/rx/delete", { id });
}

/** A receiver channel, the source of a device input. */
export type ReceiverChannel = { receiver: number; channel: number };

/** Patches a receiver channel to a device input, or unpatches the input. */
export async function setInputSource(
  input: number,
  source: ReceiverChannel | null,
): Promise<void> {
  await post("/api/v1/vsc/routing/input", { input, source });
}

/** Patches a sender channel to a device output, or unpatches the channel. */
export async function setSenderOutput(
  sender: number,
  channel: number,
  output: number | null,
): Promise<void> {
  await post("/api/v1/vsc/routing/sender", { sender, channel, output });
}

/** Consecutive device channels under one name; `first` counts from 0. */
export type ChannelGroup = { name: string; first: number; channels: number };
export type ChannelGroups = {
  inputs: ChannelGroup[];
  outputs: ChannelGroup[];
};

/** Configure the device's channel groups, or go back to stereo pairs with `null`. */
export async function setChannelGroups(
  groups: ChannelGroups | null,
): Promise<void> {
  await post("/api/v1/vsc/device/groups", { groups });
}

/** Shows applications the current channel names, which briefly interrupts their audio. */
export async function applyChannelNames(): Promise<void> {
  await post("/api/v1/vsc/device/channel-names/apply");
}
