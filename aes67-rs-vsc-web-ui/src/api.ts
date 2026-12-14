export async function fetchAppName(): Promise<string> {
  const apiUrl = "/api/v1/backend/app-name";

  const response = await fetch(apiUrl, {
    method: "GET",
  });

  if (!response.ok) {
    throw new Error(`Failed to fetch app name: ${response.statusText}`);
  }

  return await response.text();
}

export async function stopVsc(): Promise<void> {
  const apiUrl = "/api/v1/vsc/stop";
  const response = await fetch(apiUrl, {
    method: "POST",
  });

  if (!response.ok) {
    throw new Error(`Failed to stop VSC: ${response.statusText}`);
  }
}

export async function startVsc(): Promise<void> {
  const apiUrl = "/api/v1/vsc/start";
  const response = await fetch(apiUrl, {
    method: "POST",
  });

  if (!response.ok) {
    throw new Error(`Failed to start VSC: ${response.statusText}`);
  }
}

/** The ID in a `{ id }` response, as a string like in worterbuch keys. */
async function createdId(response: Response): Promise<string> {
  const { id } = (await response.json()) as { id: number };
  return String(id);
}

/** Creates the configuration of a new sender and returns its ID. */
export async function createSenderConfig(): Promise<string> {
  const response = await fetch("/api/v1/vsc/tx/create/config", {
    method: "POST",
  });

  if (!response.ok) {
    throw new Error(`Failed to create sender config: ${response.statusText}`);
  }

  return createdId(response);
}

/** Where the configuration of a new receiver comes from; none for a blank one. */
export type ReceiverSource =
  { sessionId: string } | { content: string } | { url: string };

/** Creates the configuration of a new receiver and returns its ID. */
export async function createReceiverConfig(
  source?: ReceiverSource,
): Promise<string> {
  const response = await fetch("/api/v1/vsc/rx/create/config", {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ sdp: source ?? null }),
  });

  if (!response.ok) {
    // the agent responds with the reason, e.g. why an SDP could not be used
    throw new Error((await response.text()) || response.statusText);
  }

  return createdId(response);
}

export async function createSender(id: number): Promise<void> {
  const apiUrl = "/api/v1/vsc/tx/create";
  const response = await fetch(apiUrl, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ id }),
  });

  if (!response.ok) {
    throw new Error(`Failed to create sender: ${response.statusText}`);
  }
}

export async function createReceiver(id: number): Promise<void> {
  const apiUrl = "/api/v1/vsc/rx/create";
  const response = await fetch(apiUrl, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ id }),
  });

  if (!response.ok) {
    throw new Error(`Failed to create receiver: ${response.statusText}`);
  }
}

export async function updateSender(id: number): Promise<void> {
  const apiUrl = "/api/v1/vsc/tx/update";
  const response = await fetch(apiUrl, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ id }),
  });

  if (!response.ok) {
    throw new Error(`Failed to update sender: ${response.statusText}`);
  }
}

export async function updateReceiver(id: number): Promise<void> {
  const url = "/api/v1/vsc/rx/update";
  const response = await fetch(url, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ id }),
  });

  if (!response.ok) {
    throw new Error(`Failed to update receiver: ${response.statusText}`);
  }
}

export async function deleteSender(id: number): Promise<void> {
  const apiUrl = "/api/v1/vsc/tx/delete";
  const response = await fetch(apiUrl, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ id }),
  });

  if (!response.ok) {
    throw new Error(`Failed to delete sender: ${response.statusText}`);
  }
}

export async function deleteReceiver(id: number): Promise<void> {
  const apiUrl = "/api/v1/vsc/rx/delete";
  const response = await fetch(apiUrl, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ id }),
  });

  if (!response.ok) {
    throw new Error(`Failed to delete receiver: ${response.statusText}`);
  }
}
