use ouroboros::self_referencing;
use regex::Regex;

use crate::consts::KEY_F4;
use crate::rime::Rime;
use crate::utils;

/// struct that stores matched raw text and its matches
#[self_referencing]
struct InputInternal {
    pub raw_text: String,
    #[borrows(raw_text)]
    pub pinyin: &'this str,
    #[borrows(raw_text)]
    pub select: &'this str,
}

impl InputInternal {
    /// if matches, take ownership of &str, and self-reference it.
    pub fn from_str(re: &Regex, text: &str) -> Option<Self> {
        re.captures(text).map(|caps| {
            let start = caps.get(0).unwrap().start();
            let raw_text = caps.get(0).unwrap().as_str().to_owned();
            InputInternalBuilder {
                raw_text,
                pinyin_builder: |raw_text| {
                    let m = caps.name("py").unwrap();
                    &raw_text[m.start() - start..m.end() - start]
                },
                select_builder: |raw_text| {
                    let m = caps.name("se").unwrap();
                    &raw_text[m.start() - start..m.end() - start]
                },
            }
            .build()
        })
    }
}

pub struct Input {
    internal: InputInternal,
    is_schema: bool,
}

impl Input {
    pub fn new(re: &Regex, text: &str, schema_trigger: &str) -> Option<Self> {
        InputInternal::from_str(re, text).map(|internal| {
            let is_schema = utils::is_schema_triggered(internal.borrow_pinyin(), schema_trigger);
            Input {
                internal,
                is_schema,
            }
        })
    }

    pub fn raw_text(&self) -> &str {
        self.internal.borrow_raw_text()
    }

    pub fn pinyin(&self) -> &str {
        self.internal.borrow_pinyin()
    }

    pub fn select(&self) -> &str {
        self.internal.borrow_select()
    }

    pub fn is_schema(&self) -> bool {
        self.is_schema
    }
    pub fn is_selecting(&self) -> bool {
        !self.internal.borrow_select().is_empty()
    }

    #[inline]
    fn process_pinyin(&self, rime: &Rime, session_id: usize) {
        if self.is_schema() {
            // TODO: support other shortcuts?
            rime.process_key(session_id, KEY_F4);
        } else {
            rime.process_str(session_id, self.pinyin());
        }
    }

    #[inline]
    fn process_select(&self, rime: &Rime, session_id: usize) {
        rime.process_str(session_id, self.select());
    }
}

/// save input state
pub struct InputState {
    input: Input,
    session_id: usize,
    offset: usize,
    is_incomplete: bool,
}

/// result of handling new input
pub struct InputResult {
    /// session id after handling new input
    pub session_id: usize,
    /// sometimes extra offset is caused by new input
    pub extra_offset: usize,
    /// whether the rime session was rebuilt from scratch
    pub rebuilt: bool,
}

impl InputState {
    pub fn new(input: Input, session_id: usize, offset: usize, is_incomplete: bool) -> InputState {
        InputState {
            input,
            session_id,
            offset,
            is_incomplete,
        }
    }

    pub fn session_id(&self) -> usize {
        self.session_id
    }

    #[inline]
    fn assemble_result(session_id: usize, pinyin: &str, raw_input: Option<String>) -> InputResult {
        let extra_offset = raw_input
            .and_then(utils::option_string)
            .and_then(|rime_raw_input| pinyin.rfind(&rime_raw_input))
            .unwrap_or(0);
        InputResult {
            session_id,
            extra_offset,
            rebuilt: false,
        }
    }

    pub fn first_input(new_input: &Input) -> InputResult {
        let rime = Rime::global();
        let session_id = rime.create_session();

        new_input.process_pinyin(rime, session_id);
        new_input.process_select(rime, session_id);

        let raw_input = rime.get_raw_input(session_id);
        let mut res = Self::assemble_result(session_id, new_input.pinyin(), raw_input);
        res.rebuilt = true;
        res
    }

    /// Append suffixes when `new_input` only extends the stored input.
    /// Returns (pinyin_suffix, select_suffix) on success.
    fn appended_suffixes<'a>(&self, new_input: &'a Input) -> Option<(&'a str, &'a str)> {
        let pinyin = new_input.pinyin().strip_prefix(self.input.pinyin())?;
        let select = new_input.select().strip_prefix(self.input.select())?;
        Some((pinyin, select))
    }

    fn continue_input(&self, new_input: &Input) -> Option<InputResult> {
        let (pinyin_suffix, select_suffix) = self.appended_suffixes(new_input)?;
        let rime = Rime::global();
        let session_id = self.session_id;
        // 1. handle pinyin of new_input
        if !pinyin_suffix.is_empty() {
            rime.process_str(session_id, pinyin_suffix);
        }
        // 2. get raw input before handling select or we may get empty string
        let raw_input = rime.get_raw_input(session_id);
        // 3. handle select of new_input
        if !select_suffix.is_empty() {
            rime.process_str(session_id, select_suffix);
        }
        Some(Self::assemble_result(
            session_id,
            new_input.pinyin(),
            raw_input,
        ))
    }

    pub fn apply_input(&self, new_offset: usize, input: &Input, _max_tokens: usize) -> InputResult {
        let rime = Rime::global();
        // 1. totally new typing (create new session)
        if !rime.find_session(self.session_id) {
            return Self::first_input(input);
        }
        // 2. typing with new offset (destroy old session and create one)
        if self.offset != new_offset || !self.is_incomplete {
            rime.destroy_session(self.session_id);
            return Self::first_input(input);
        }
        // 3. append-only typing keeps the session (and its paging state)
        if self.offset == new_offset && self.is_incomplete {
            if let Some(result) = self.continue_input(input) {
                return result;
            }
        }
        // 4. deletion, replacement, offset change or any other edit: replay the
        //    whole pinyin on the existing session. `clear_composition` resets
        //    the composition/paging state, while creating a new session would
        //    cost ~30ms per keystroke (librime session setup) and make
        //    backspace feel laggy.
        self.rebuild_input(input)
    }

    /// Reset the composition of the current session and replay `new_input`.
    fn rebuild_input(&self, new_input: &Input) -> InputResult {
        let rime = Rime::global();
        let session_id = self.session_id;
        rime.clear_composition(session_id);
        new_input.process_pinyin(rime, session_id);
        new_input.process_select(rime, session_id);
        let raw_input = rime.get_raw_input(session_id);
        let mut res = Self::assemble_result(session_id, new_input.pinyin(), raw_input);
        res.rebuilt = true;
        res
    }
}
