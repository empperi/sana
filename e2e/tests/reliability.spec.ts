import { test, expect, type Page } from '@playwright/test';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import * as path from 'node:path';

test('subscribe recovers after a 40-second database outage without reload', async ({
  page,
  browser,
}) => {
  test.setTimeout(150_000);
  const contextB = await browser.newContext();
  const pageB = await contextB.newPage();
  const sockets: Array<{ close: () => Promise<void> }> = [];
  const frames: string[] = [];

  await page.routeWebSocket('**/ws', (ws) => {
    const server = ws.connectToServer();
    sockets.push(server);
    server.onMessage((message) => {
      frames.push(message.toString());
      ws.send(message);
    });
  });

  const userA = randomName('alice');
  const userB = randomName('bob');
  const channelName = randomName('chat');

  try {
    await register(page, userA, 'Password123!');
    await createChannel(page, channelName);
    await register(pageB, userB, 'Password123!');
    await joinChannel(pageB, channelName);
    await expect(page.getByTestId('connection-status')).toHaveText('Connected');
    await expect(pageB.getByTestId('connection-status')).toHaveText('Connected');
    await expect.poll(() => sockets.length).toBeGreaterThan(0);

    const beforeOutage = `before_${Date.now()}`;
    await sendMessage(pageB, beforeOutage);
    await expect(page.getByTestId('chat-history')).toContainText(beforeOutage);

    let outageActive = false;
    let recoveryStart = 0;
    try {
      await renameMessagesTable('messages', 'messages_e2e_outage');
      outageActive = true;
      const outageStartedAt = Date.now();
      await sockets[0].close();
      await expect
        .poll(
          () =>
            frames.some(
              (frame) =>
                frame.startsWith('ERROR') &&
                frame.includes(`destination:/topic/${channelName}`),
            ),
          { timeout: 15_000 },
        )
        .toBe(true);

      const remainingOutage = Math.max(
        0,
        40_000 - (Date.now() - outageStartedAt),
      );
      const { promise, resolve } = Promise.withResolvers<void>();
      setTimeout(resolve, remainingOutage);
      await promise;
      recoveryStart = frames.length;
    } finally {
      if (outageActive) {
        await renameMessagesTable('messages_e2e_outage', 'messages');
        outageActive = false;
      }
    }

    await expect
      .poll(
        () =>
          frames.slice(recoveryStart).some(
            (frame) =>
              frame.startsWith('MESSAGE') &&
              frame.includes(`destination:/topic/${channelName}`) &&
              frame.includes('metadata'),
          ),
        { timeout: 90_000 },
      )
      .toBe(true);

    const afterRecovery = `after_${Date.now()}`;
    await sendMessage(pageB, afterRecovery);
    await expect(page.getByTestId('chat-history')).toContainText(afterRecovery);
    await expect(page).toHaveURL(/\/$/);
  } finally {
    await contextB.close();
  }
});

test('websocket stays open beyond the stability interval', async ({ page }) => {
  test.setTimeout(45_000);
  let socketCount = 0;
  let closeCount = 0;

  await page.routeWebSocket('**/ws', (ws) => {
    socketCount += 1;
    ws.onClose(() => {
      closeCount += 1;
    });
    const server = ws.connectToServer();
    server.onMessage((message) => ws.send(message));
  });

  await register(page, randomName('socket'), 'Password123!');
  await createChannel(page, randomName('chat'));
  await expect(page.getByTestId('connection-status')).toHaveText('Connected');

  await page.waitForTimeout(25_000);
  expect(socketCount).toBe(1);
  expect(closeCount).toBe(0);

  const text = `after_${Date.now()}`;
  await sendMessage(page, text);
  await expect(page.getByTestId('chat-history')).toContainText(text);
});

test('logout and login as another user clears previous state in the same tab', async ({
  page,
  browser,
}) => {
  test.setTimeout(60_000);
  const contextB = await browser.newContext();
  const pageB = await contextB.newPage();
  const userA = randomName('alice');
  const userB = randomName('bob');
  const channelName = randomName('private');
  const privateMessage = `private_${Date.now()}`;

  try {
    await register(pageB, userB, 'Password123!');
    await register(page, userA, 'Password123!');
    await createChannel(page, channelName);
    await sendMessage(page, privateMessage);
    await expect(page.getByTestId('chat-history')).toContainText(privateMessage);

    await page.getByTestId('file-input').setInputFiles({
      name: 'private.txt',
      mimeType: 'text/plain',
      buffer: Buffer.from('private attachment'),
    });
    await expect(page.getByTestId(/pending-attachment-/)).toHaveCount(1);

    await page.getByTestId('profile-button').click();
    await page.getByTestId('logout-button').click();
    await expect(page).toHaveURL(/\/login/);

    await page.getByTestId('username-input').fill(userB);
    await page.getByTestId('password-input').fill('Password123!');
    await page.getByTestId('auth-submit').click();
    await expect(page).toHaveURL(/\/$/);
    await expect(page.getByTestId('profile-button')).toContainText(userB);
    await expect(page.getByTestId('channel-list')).not.toContainText(channelName);
    await expect(page.getByTestId('chat-history')).not.toContainText(privateMessage);
    await expect(page.getByTestId(/pending-attachment-/)).toHaveCount(0);
  } finally {
    await contextB.close();
  }
});

async function register(page: Page, username: string, password: string) {
  await page.goto('/register');
  await page.getByTestId('username-input').fill(username);
  await page.getByTestId('password-input').fill(password);
  await page.getByTestId('auth-submit').click();
  await expect(page).toHaveURL(/\/$/);
}

async function createChannel(page: Page, channelName: string) {
  await page.getByTestId('open-create-channel-modal').click();
  await page.getByTestId('new-channel-input').fill(channelName);
  await page.getByTestId('create-channel-button').click();
  await expect(page.getByTestId('chat-header')).toContainText(`# ${channelName}`);
}

async function joinChannel(page: Page, channelName: string) {
  await page.getByTestId('browse-channels-button').click();
  await page.getByTestId('search-channels-input').fill(channelName);
  await page.getByTestId('join-channel-button').click();
  await expect(page.getByTestId('chat-header')).toContainText(`# ${channelName}`);
}

async function sendMessage(page: Page, text: string) {
  await page.getByTestId('chat-input').fill(text);
  await page.getByTestId('send-message-button').click();
}

async function renameMessagesTable(source: string, target: string) {
  const composeFile = path.resolve(__dirname, '../../docker-compose.e2e.yml');
  const args = [
    'compose',
    '-f',
    composeFile,
    '--project-name',
    'sana-e2e',
    'exec',
    '-T',
    'db',
    'psql',
    '-U',
    'sana_user',
    '-d',
    'sana_db',
    '-v',
    'ON_ERROR_STOP=1',
    '-c',
    `ALTER TABLE ${source} RENAME TO ${target}`,
  ];
  await promisify(execFile)('docker', args);
}

function randomName(prefix: string) {
  return `${prefix}_${Math.floor(Math.random() * 1000000)}`;
}
