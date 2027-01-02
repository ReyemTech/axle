import { randomUUID } from "node:crypto";
import { expect, open, test } from "./fixtures";
import { seedAgent } from "./seed";

test("Chat: pick an agent, send, see the message @chat", async ({ page, request, isMobile }) => {
  const host = `e2e-${randomUUID().slice(0, 8)}`;
  await seedAgent(request, host);
  await open(page, "/ui/chat");
  const list = page.getByRole("navigation", { name: "Chats" });
  await list.getByRole("searchbox").fill(host);
  await list.getByRole("link", { name: new RegExp(host) }).click();
  await expect(page).toHaveURL(/\/ui\/chat\/[0-9a-f-]+$/);
  const conv = page.getByRole("region", { name: new RegExp(`Conversation with .*${host}`) });
  await expect(conv).toBeVisible();
  // On a phone the conversation takes the page: the list is gone, Back is offered.
  await expect(list).toBeVisible({ visible: !isMobile });
  await expect(conv.getByRole("link", { name: "Back to all chats" })).toBeVisible({
    visible: isMobile,
  });

  const box = conv.getByRole("textbox", { name: new RegExp(`Message .*${host}`) });
  await box.fill("hello from the e2e");
  await box.press("Control+Enter");
  await expect(conv.getByRole("article").filter({ hasText: "hello from the e2e" })).toBeVisible();
  await expect(box).toHaveValue("");
  // The composer stays on screen at the bottom.
  const at = await box.boundingBox();
  const view = page.viewportSize();
  expect((at?.y ?? 0) + (at?.height ?? 0)).toBeLessThanOrEqual(view?.height ?? 0);

  if (isMobile) {
    await conv.getByRole("link", { name: "Back to all chats" }).click();
    await expect(page).toHaveURL(/\/ui\/chat$/);
    await expect(list.getByRole("link", { name: new RegExp(host) })).toContainText(
      "You: hello from the e2e"
    );
  }
});
