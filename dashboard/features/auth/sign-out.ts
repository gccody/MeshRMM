// Asks the server to end the session, and says whether it did. The cookie is
// HttpOnly, so only the server can remove it: when this fails, reloading the
// page signs the browser back in.
export async function endSession(send: () => Promise<Response>): Promise<boolean> {
  try {
    const response = await send();
    await response.body?.cancel();
    return response.ok;
  } catch {
    return false;
  }
}
