//! The word stemmers of the Snowball project (https://snowballstem.org), as
//! its compiler generates them for Rust from the commit that PostgreSQL 19.0
//! has in src/backend/snowball: 2d2e312df56f2ede014a4ffb3e91e6dea43c24be of
//! 2025-12-15 (`make rust`). See COPYING for the licence. To update them, copy
//! rust/src/snowball/ of a newer Snowball.

pub mod snowball;

use snowball::algorithms::*;
use snowball::SnowballEnv;

/// What a stemmer does with a word in lower case
pub type Stemmer = fn(&str) -> String;

macro_rules! stemmers {
    ($($name:expr => $module:ident,)*) => {
        /// The languages that there are stemmers for
        pub const LANGUAGES: &'static [(&'static str, Stemmer)] = &[$(($name, {
            fn stem(word: &str) -> String {
                let mut env = SnowballEnv::create(word);
                $module::stem(&mut env);
                env.get_current().into_owned()
            }
            stem
        }),)*];
    };
}

stemmers! {
    "arabic" => arabic_stemmer,
    "armenian" => armenian_stemmer,
    "basque" => basque_stemmer,
    "catalan" => catalan_stemmer,
    "danish" => danish_stemmer,
    "dutch" => dutch_stemmer,
    "dutch_porter" => dutch_porter_stemmer,
    "english" => english_stemmer,
    "esperanto" => esperanto_stemmer,
    "estonian" => estonian_stemmer,
    "finnish" => finnish_stemmer,
    "french" => french_stemmer,
    "german" => german_stemmer,
    "greek" => greek_stemmer,
    "hindi" => hindi_stemmer,
    "hungarian" => hungarian_stemmer,
    "indonesian" => indonesian_stemmer,
    "irish" => irish_stemmer,
    "italian" => italian_stemmer,
    "lithuanian" => lithuanian_stemmer,
    "nepali" => nepali_stemmer,
    "norwegian" => norwegian_stemmer,
    "polish" => polish_stemmer,
    "porter" => porter_stemmer,
    "portuguese" => portuguese_stemmer,
    "romanian" => romanian_stemmer,
    "russian" => russian_stemmer,
    "serbian" => serbian_stemmer,
    "spanish" => spanish_stemmer,
    "swedish" => swedish_stemmer,
    "tamil" => tamil_stemmer,
    "turkish" => turkish_stemmer,
    "yiddish" => yiddish_stemmer,
}

#[cfg(test)]
mod tests {
    #[test]
    fn some_words() {
        let stem = |l: &str, w: &str| super::LANGUAGES.iter().find(|x| x.0 == l).unwrap().1(w);
        assert_eq!(stem("english", "running"), "run");
        assert_eq!(stem("german", "häuser"), "haus");
        assert_eq!(stem("russian", "книги"), "книг");
    }
}
