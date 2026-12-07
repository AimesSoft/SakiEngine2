use saki_vm::UiState;

use crate::NativeUiRuntime;

impl NativeUiRuntime {
    pub(crate) fn tick_typewriter_preview(&mut self, dt: f32, state: &UiState) {
        let quotes = resolve_preview_quotes(state);
        let q_len = quotes.len().max(1);

        let replay_changed = state.preview_replay_seq != self.tw_preview_last_replay_seq;
        let params_changed = state.settings.script_language != self.tw_preview_last_lang
            || (state.settings.text_cps - self.tw_preview_last_cps).abs() > 0.5
            || state.settings.punctuation_pause != self.tw_preview_last_punct_pause
            || (state.settings.auto_forward_time - self.tw_preview_last_auto_time).abs() > 0.05;

        if replay_changed || params_changed {
            if replay_changed {
                self.tw_preview_last_replay_seq = state.preview_replay_seq;
                self.tw_preview_quote_idx = (self.tw_preview_quote_idx + 1) % q_len;
            }
            self.tw_preview_last_lang = state.settings.script_language.clone();
            self.tw_preview_last_cps = state.settings.text_cps;
            self.tw_preview_last_punct_pause = state.settings.punctuation_pause;
            self.tw_preview_last_auto_time = state.settings.auto_forward_time;
            self.tw_preview_chars = 0;
            self.tw_preview_char_accum = 0.0;
            self.tw_preview_pause_timer = 0.0;
            self.tw_preview_hold_timer = 0.0;
            self.tw_preview_fade.reset();
        }

        let q_idx = self.tw_preview_quote_idx % q_len;
        let q = quotes[q_idx];
        let q_chars: Vec<char> = q.chars().collect();
        let total_chars = q_chars.len();
        let cps = state.settings.text_cps;
        let instant = cps <= 0.5 || cps >= 200.0;
        let hold_limit = state.settings.auto_forward_time.clamp(0.8, 5.0);

        if instant {
            self.tw_preview_chars = total_chars;
            self.tw_preview_hold_timer += dt;
            if self.tw_preview_hold_timer >= hold_limit {
                self.tw_preview_quote_idx = (self.tw_preview_quote_idx + 1) % q_len;
                self.tw_preview_chars = 0;
                self.tw_preview_char_accum = 0.0;
                self.tw_preview_pause_timer = 0.0;
                self.tw_preview_hold_timer = 0.0;
                self.tw_preview_fade.reset();
            }
        } else if self.tw_preview_chars >= total_chars {
            self.tw_preview_hold_timer += dt;
            if self.tw_preview_hold_timer >= hold_limit {
                self.tw_preview_quote_idx = (self.tw_preview_quote_idx + 1) % q_len;
                self.tw_preview_chars = 0;
                self.tw_preview_char_accum = 0.0;
                self.tw_preview_pause_timer = 0.0;
                self.tw_preview_hold_timer = 0.0;
                self.tw_preview_fade.reset();
            }
        } else if self.tw_preview_pause_timer > 0.0 {
            self.tw_preview_pause_timer = (self.tw_preview_pause_timer - dt).max(0.0);
        } else {
            let eff_cps = cps.max(10.0);
            let char_interval = 1.0 / eff_cps;
            self.tw_preview_char_accum += dt * eff_cps;
            while self.tw_preview_char_accum >= 1.0 && self.tw_preview_chars < total_chars {
                self.tw_preview_char_accum -= 1.0;
                let emitted_ch = q_chars[self.tw_preview_chars];
                self.tw_preview_chars += 1;
                if state.settings.punctuation_pause
                    && self.tw_preview_chars < total_chars
                    && is_preview_pause_punct(emitted_ch)
                    && !q_chars
                        .get(self.tw_preview_chars)
                        .is_some_and(|&next| is_preview_pause_punct(next) || is_closing_quote(next))
                {
                    self.tw_preview_pause_timer = char_interval * 5.2;
                    self.tw_preview_char_accum = 0.0;
                    break;
                }
            }
        }

        let active_idx = self.tw_preview_quote_idx % q_len;
        let active_q = quotes[active_idx];
        let active_total = active_q.chars().count();
        let vis = if instant {
            active_total
        } else {
            self.tw_preview_chars.min(active_total)
        };
        self.tw_preview_fade.sync(
            active_q,
            active_idx,
            vis,
            instant || vis >= active_total,
            instant,
            state.settings.typewriter_blur,
            self.clock,
            dt,
        );
    }

    pub(crate) fn current_tw_preview_text(&self, state: &UiState) -> String {
        let quotes = resolve_preview_quotes(state);
        let q = quotes[self.tw_preview_quote_idx % quotes.len().max(1)];
        let cps = state.settings.text_cps;
        if cps <= 0.5 || cps >= 200.0 {
            q.to_string()
        } else {
            q.chars().take(self.tw_preview_chars).collect()
        }
    }

    pub(crate) fn is_tw_preview_typing(&self, state: &UiState) -> bool {
        let cps = state.settings.text_cps;
        if cps <= 0.5 || cps >= 200.0 {
            return false;
        }
        let quotes = resolve_preview_quotes(state);
        let q = quotes[self.tw_preview_quote_idx % quotes.len().max(1)];
        self.tw_preview_chars < q.chars().count()
    }
}

fn is_preview_pause_punct(ch: char) -> bool {
    matches!(ch, '，' | '。' | '—' | '？' | '！' | '、' | ',' | '.' | '?' | '!')
}

fn is_closing_quote(ch: char) -> bool {
    matches!(ch, '”' | '」' | '』' | '’' | '）' | ')' | '"' | '\'')
}

fn resolve_preview_quotes<'a>(state: &'a UiState) -> Vec<&'a str> {
    if !state.preview_samples.is_empty() {
        let custom: Vec<&str> = state
            .preview_samples
            .iter()
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .collect();
        if !custom.is_empty() {
            return custom;
        }
    }
    preview_quotes_for_lang(&state.settings.script_language)
        .iter()
        .copied()
        .collect()
}

fn preview_quotes_for_lang(lang: &str) -> &'static [&'static str; 8] {
    const ZHS: [&str; 8] = [
        "平凡的天才展现自己的才能，真正的天才让人忘记才能。",
        "人什么的，大半都是幻影一般的东西，真正重要的人和物只有一点点。所以，我只相信重要的东西。",
        "对于真正空虚的人来说，幸福圆满的故事只会沉重得让人窒息。",
        "决定绘画价值的不是作者，而是观众。",
        "努力不会辜负人。说到底，努力的总量就和命运的恩惠没有任何关系。",
        "几乎所有人都会意识到自己并不是什么特别的存在。",
        "高喊着虚无缥缈的口号行动，只能迎来虚妄的结局。",
        "世上能够将美视为纯粹的“美”去爱的人非常少见，这世间满是瞎眼的废物。",
    ];
    const ZHC: [&str; 8] = [
        "平凡的天才展現自己的才能，真正的天才讓人忘記才能。",
        "人什麼的，大半都是幻影一般的東西，真正重要的人和物只有一點點。所以，我只相信重要的東西。",
        "對於真正空虛的人來說，幸福圓滿的故事只會沉重得讓人窒息。",
        "決定繪畫價值的不是作者，而是觀眾。",
        "努力不會辜負人。說到底，努力的總量就和命運的恩惠沒有任何關係。",
        "幾乎所有人都會意識到自己並不是什麼特別的存在。",
        "高喊著虛無縹緲的口號行動，只能迎來虛妄的結局。",
        "世上能夠將美視為純粹的「美」去愛的人非常少見，這世間滿是瞎眼的廢物。",
    ];
    const EN: [&str; 8] = [
        "Ordinary geniuses show their talent; true geniuses make people forget it exists.",
        "Most people are like phantoms; only a handful of people and things truly matter. So I trust only what is important.",
        "For someone truly hollow inside, a story filled only with happiness feels suffocatingly heavy.",
        "The value of a painting is decided not by the artist, but by the viewer.",
        "Effort never betrays. In the end, the amount of effort has nothing to do with the favor of fate.",
        "Almost everyone comes to realize that they are nothing special.",
        "Those who act while shouting empty slogans will meet nothing but an empty ending.",
        "Very few can love beauty as beauty itself; this world is overflowing with blind fools.",
    ];
    const JP: [&str; 8] = [
        "凡庸な天才は才能を見せびらかし、本物の天才は才能を忘れさせる。",
        "人間なんて、その大半が幻みたいなものだ。本当に大事な人間や物なんて、ほんのひと握り。だから、俺は大事な物しか信じない。",
        "本当に空虚な人間にとって、幸福なだけの物語は息が詰まるほど重い。",
        "絵の価値を決めるのは作者じゃない、観る者だ。",
        "努力は人を裏切らない。結局、努力の総量と運命の恩恵は、何の関係もない。",
        "ほとんどの人間は、自分が特別な存在ではないと気付く。",
        "空虚なスローガンを叫んで行動する者には、空虚な結末しか待っていない。",
        "美を、ただ純粋な“美”として愛でることが出来る人間は、この世にそう多くはない。この世は、節穴の腑抜けで満ちている。",
    ];
    const KO: [&str; 8] = [
        "평범한 천재는 재능을 드러내고, 진정한 천재는 재능의 존재마저 잊게 한다.",
        "대부분의 사람은 환영과 같다. 정말 중요한 사람과 일은 극히 적다. 그래서 나는 중요한 것만 믿는다.",
        "마음이 텅 빈 사람에게 행복만 가득한 이야기는 숨 막히도록 무겁다.",
        "그림의 가치를 정하는 것은 화가가 아니라 보는 사람이다.",
        "노력은 배신하지 않는다. 결국 노력의 양은 운명의 호의와 아무 상관이 없다.",
        "거의 모든 사람은 언젠가 자신이 특별하지 않다는 사실을 깨닫는다.",
        "공허한 구호만 외치며 행동하는 이에게는 공허한 결말만이 기다린다.",
        "아름다움을 그 자체로 사랑할 수 있는 사람은 드물다. 이 세상은 눈먼 어리석은 자들로 가득하다.",
    ];
    match lang {
        "zhc" => &ZHC,
        "en" => &EN,
        "jp" => &JP,
        "ko" => &KO,
        _ => &ZHS,
    }
}
