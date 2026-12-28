import type { Rholet } from "@rholet/sdk";

/** Hands something that happened outside a turn to the model, which starts a turn when none runs. */
export const tell = async (rholet: Rholet, text: string, images: { media_type: string; data: string }[] = []) => {
  const session = await rholet.sessions.connect(rholet.session.id);
  try {
    await session.call("session.prompt", { text, images });
  } finally {
    session.close();
  }
};
