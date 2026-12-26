import { test, expect } from '@playwright/test';

const authPayload = JSON.stringify({
  user_id: '00000000-0000-0000-0000-000000000002',
  username: 'auth_check_user',
});

test('auth check 500 shows an error and stays off login', async ({ page }) => {
  await page.route('**/api/auth/me', (route) =>
    route.fulfill({
      status: 500,
      contentType: 'application/json',
      body: JSON.stringify({ error: 'database unavailable' }),
    }),
  );

  await page.goto('/');
  await expect(page.getByTestId('auth-check-error')).toBeVisible();
  await page.waitForTimeout(600);
  await expect(page).toHaveURL(/\/$/);
  await expect(page.getByTestId('auth-check-error')).toBeVisible();
});

test('auth check recovers automatically after a 500', async ({ page }) => {
  let requests = 0;
  await page.route('**/api/auth/me', (route) => {
    requests += 1;
    return route.fulfill({
      status: requests === 1 ? 500 : 200,
      contentType: 'application/json',
      body: requests === 1 ? JSON.stringify({ error: 'database unavailable' }) : authPayload,
    });
  });

  await page.goto('/');
  await expect(page.getByTestId('auth-check-error')).toBeVisible();
  await expect(page.getByTestId('auth-check-status')).toHaveCount(0, { timeout: 5000 });
  expect(requests).toBeGreaterThan(1);
  await expect(page).toHaveURL(/\/$/);
});

test('auth retry clears the old error and issues another request', async ({ page }) => {
  let requests = 0;
  await page.route('**/api/auth/me', async (route) => {
    requests += 1;
    await new Promise((resolve) => setTimeout(resolve, 1000));
    await route.fulfill({
      status: 500,
      contentType: 'application/json',
      body: JSON.stringify({ error: 'database unavailable' }),
    });
  });

  await page.goto('/');
  await expect(page.getByTestId('auth-check-error')).toBeVisible();
  const requestsBeforeRetry = requests;
  await page.getByTestId('auth-retry').click();
  await expect(page.getByTestId('auth-check-error')).toHaveCount(0, { timeout: 500 });
  await expect(page.getByText('Loading...')).toBeVisible();
  await expect.poll(() => requests).toBeGreaterThan(requestsBeforeRetry);
});

test('auth check 401 goes to login', async ({ page }) => {
  await page.route('**/api/auth/me', (route) =>
    route.fulfill({
      status: 401,
      contentType: 'application/json',
      body: JSON.stringify({ error: 'unauthorized' }),
    }),
  );

  await page.goto('/');
  await expect(page).toHaveURL(/\/login/);
  await expect(page.getByTestId('username-input')).toBeVisible();
});
