// The initData and globalProps editors of the source panel: the JSON a load
// hands its page, and how it compares with what the page on the canvas was
// given.

export type PageDataName = 'globalProps' | 'initData';

type PageDataState = 'edited' | 'empty' | 'error' | 'passed';

/** The elements of one editor: its tab, and the parts of the tab's panel. */
export interface PageDataElements {
  readonly editor: HTMLTextAreaElement;
  readonly format: HTMLButtonElement;
  readonly status: HTMLOutputElement;
  readonly tab: HTMLButtonElement;
}

/**
 * The value an editor's text stands for: `undefined`, which passes the page
 * nothing, for blank text, and otherwise a JSON object. Throws for any other
 * text, including other JSON, which Lynx native reads as an empty object.
 */
export function parsePageData(
  text: string,
): Record<string, unknown> | undefined {
  if (text.trim() === '') {
    return undefined;
  }
  const value: unknown = JSON.parse(text);
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw new TypeError('Expected a JSON object, such as {"key": "value"}');
  }
  return value as Record<string, unknown>;
}

/**
 * One editor. Its tab carries a mark for `data-state`, so the state reads
 * while another tab is selected: `passed` when the page on the canvas was
 * given this value, `edited` when it was given another one, `error` when the
 * text is not a JSON object, and `empty` when there is nothing on either side.
 */
export class PageDataEditor {
  readonly #elements: PageDataElements;
  readonly #name: PageDataName;
  // What the page on the canvas was given, as JSON without white space, so
  // reformatting the text is not an edit.
  #passed: string | undefined;

  constructor(name: PageDataName, elements: PageDataElements) {
    this.#name = name;
    this.#elements = elements;
    elements.editor.addEventListener('input', () => this.#update());
    elements.format.addEventListener('click', () => {
      this.text = JSON.stringify(parsePageData(this.text), null, 2);
      elements.editor.focus();
    });
    this.#update();
  }

  get text(): string {
    return this.#elements.editor.value;
  }

  set text(value: string) {
    // Writing the value drops the undo history, so the same text is left be.
    if (value !== this.text) {
      this.#elements.editor.value = value;
      this.#update();
    }
  }

  set readOnly(value: boolean) {
    this.#elements.editor.readOnly = value;
    this.#update();
  }

  /** Records the text as what the page on the canvas was given. */
  markPassed(): void {
    this.#passed = JSON.stringify(parsePageData(this.text));
    this.#update();
  }

  #update(): void {
    const { editor, format, status, tab } = this.#elements;
    let state: PageDataState;
    let message: string;
    let blank = false;
    try {
      const value = parsePageData(this.text);
      blank = value === undefined;
      if (JSON.stringify(value) !== this.#passed) {
        state = 'edited';
        message = blank
          ? 'Removed. Load the page again to apply.'
          : 'Edited. Load the page again to apply.';
      } else if (blank) {
        state = 'empty';
        message = 'Empty. The page is given none.';
      } else {
        state = 'passed';
        message = 'Passed to the page on the canvas.';
      }
    } catch (error) {
      state = 'error';
      message = (error as Error).message;
    }
    status.value = message;
    status.dataset['state'] = state;
    tab.dataset['state'] = state;
    tab.title = `${this.#name}: ${message}`;
    editor.setAttribute('aria-invalid', String(state === 'error'));
    format.disabled = editor.readOnly || blank || state === 'error';
  }
}
