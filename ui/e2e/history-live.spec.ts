import { test, expect } from '@playwright/test';
import { mockApp, mockEvents, row, type Row } from './fixtures/app-mock';

// Traffic that arrives while History is open: the event frames carry only an
// id, so the row starts as a placeholder; once it is committed the store reads
// its summary back and the row shows its method, host, path and status
// without a manual refresh.

const OLD = '01J0000000000000000000000A';
const NEW = '01J0000000000000000000000B';

test('a row that arrives live fills in its method, host, path and status once committed', async ({ page }) => {
  let rows: Row[] = [row(OLD)];
  await mockApp(page, { rows: () => rows });
  const sockets = await mockEvents(page);
  await page.goto('/');
  await expect(page.getByTestId('history-row')).toHaveCount(1);
  await expect(page.getByTestId('ws-dot')).toHaveAttribute('data-state', 'connected');

  const live = page.locator(`tr[data-testid="history-row"][data-id="${NEW}"]`);
  sockets[0].send(JSON.stringify({ type: 'received', id: NEW, seq: 1 }));
  await expect(live).toHaveAttribute('data-uncommitted', 'true');

  // The server now has the committed row; the event still carries only the id.
  rows = [
    { ...row(NEW), method: 'POST', host: 'live.example', path: '/fresh', status: 201 },
    row(OLD),
  ];
  sockets[0].send(JSON.stringify({ type: 'committed', ids: [NEW], seq: 2 }));

  await expect(live).toHaveAttribute('data-uncommitted', 'false');
  await expect(live).toContainText('POST');
  await expect(live).toContainText('live.example');
  await expect(live).toContainText('/fresh');
  await expect(live).toContainText('201');
  await expect(page.getByTestId('history-row')).toHaveCount(2);
  await expect(page.getByTestId('history-row').first()).toHaveAttribute('data-id', NEW);
});
