/*
 * DICOM Gateway archive browser.
 *
 * Searches the archive over QIDO-RS and shows the result as a tree:
 * patient → study → series → instance. Patients and studies come from the
 * search itself; series and instances are queried when their parent is first
 * expanded. Everything is rendered through textContent — no value from the
 * archive is ever interpreted as markup.
 *
 * The page is split into ES modules: a second declaration of one name is an
 * error at load time instead of silently replacing the first. This one is
 * imported last; it runs the search the address asks for.
 */

import './basket.js';
import './detail.js';
import './send.js';
import './delete.js';
import './url.js';
import { form, input } from './common.js';
import { submit } from './tree.js';

// ── Wiring ────────────────────────────────────────────────────────────────

form.addEventListener('submit', (e) => {
  e.preventDefault();
  submit();
});

const initial = new URLSearchParams(location.search).get('q');
if (initial) {
  input.value = initial;
  submit();
} else {
  input.focus();
}
