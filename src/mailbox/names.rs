//! Short task IDs that people can read, remember and type, such as
//! `brisk-fern-482`. There are 36 million, and a taken one is never reused.
use anyhow::Result;

const ADJECTIVES: &[&str] = &[
    "able", "active", "adept", "aerial", "agile", "airy", "alert", "alpine", "amber", "amused", "aqua", "arctic",
    "astral", "auburn", "awake", "azure", "balmy", "benign", "blue", "bold", "bouncy", "brave", "breezy", "bright",
    "brisk", "bronze", "bubbly", "busy", "calm", "candid", "cheery", "chill", "chilly", "clear", "clever", "cloudy",
    "comfy", "cool", "copper", "coral", "cozy", "crafty", "curly", "dainty", "dandy", "dapper", "daring", "deft",
    "dewy", "dreamy", "eager", "early", "easy", "elated", "epic", "fair", "fancy", "fine", "fleet", "floral", "fluffy",
    "fond", "free", "fresh", "frosty", "funky", "funny", "fuzzy", "gentle", "glad", "glossy", "golden", "good",
    "grand", "grassy", "great", "green", "happy", "hardy", "hazel", "hazy", "hearty", "hidden", "honest", "humble",
    "hushed", "icy", "jade", "jaunty", "jolly", "joyful", "just", "keen", "kind", "kindly", "leafy", "light", "lilac",
    "limber", "lively", "lofty", "lovely", "lucent", "lucid", "lucky", "lunar", "magic", "marine", "mellow", "merry",
    "mild", "misty", "modern", "modest", "mossy", "muted", "navy", "neat", "new", "nice", "nifty", "nimble", "noble",
    "orange", "pale", "pastel", "perky", "pink", "placid", "plucky", "plush", "poetic", "polite", "prime", "proud",
    "quick", "quiet", "rainy", "rapid", "rare", "ready", "real", "regal", "rocky", "rosy", "round", "royal", "ruby",
    "rural", "rustic", "sandy", "serene", "shiny", "shy", "silky", "silver", "sleek", "sleepy", "small", "smart",
    "smooth", "snowy", "snug", "soft", "solar", "solid", "sound", "spare", "speedy", "spring", "spry", "starry",
    "steady", "still", "sunny", "sure", "sweet", "swift", "tall", "teal", "tidy", "tiny", "toasty", "true", "trusty",
    "upbeat", "velvet", "violet", "vivid", "warm", "wavy", "wild", "windy", "winter", "wise", "witty", "woolly",
    "worthy", "young", "zesty",
];

const PLANTS: &[&str] = &[
    "acacia", "agave", "alder", "alfalfa", "almond", "aloe", "alyssum", "anise", "apple", "apricot", "arnica",
    "arugula", "ash", "aspen", "aster", "azalea", "balsam", "bamboo", "baobab", "barley", "basil", "bay", "bean",
    "beech", "begonia", "birch", "bluet", "borage", "boxwood", "bramble", "burdock", "cacao", "cactus", "caraway",
    "carob", "carrot", "cassava", "catmint", "catnip", "cattail", "cedar", "celosia", "chard", "chicory", "chili",
    "chive", "citron", "citrus", "clover", "cocoa", "coffee", "coleus", "corn", "cosmos", "cress", "crocus", "currant",
    "cypress", "dahlia", "daikon", "daisy", "damson", "dogwood", "durian", "elder", "elm", "endive", "fava", "fennel",
    "fern", "fig", "fir", "flax", "freesia", "garlic", "gentian", "gerbera", "ginkgo", "gourd", "grape", "grass",
    "guava", "hazel", "heather", "hickory", "holly", "hops", "hosta", "hyssop", "iris", "ivy", "jasmine", "jonquil",
    "juniper", "kale", "kiwi", "larch", "laurel", "leek", "lemon", "lentil", "lettuce", "lilac", "lily", "lime",
    "linden", "lobelia", "loquat", "lotus", "lovage", "lupine", "lychee", "maize", "mallow", "mango", "maple",
    "millet", "mimosa", "mint", "moss", "mullein", "mustard", "myrtle", "nettle", "nutmeg", "oak", "oat", "okra",
    "olive", "onion", "orchid", "oregano", "palm", "papaya", "papyrus", "parsley", "parsnip", "pea", "peach", "pear",
    "pecan", "pepper", "petunia", "phlox", "pine", "plum", "poppy", "potato", "privet", "pumpkin", "quince", "radish",
    "redbud", "redwood", "reed", "rhubarb", "rice", "rose", "roselle", "rowan", "rue", "rye", "saffron", "sage",
    "sago", "salvia", "sedge", "sedum", "sequoia", "sesame", "sorghum", "sorrel", "spelt", "spinach", "spruce",
    "squash", "stevia", "sumac", "sundew", "tansy", "taro", "tea", "teak", "thistle", "thyme", "tomato", "tulip",
    "turnip", "vanilla", "verbena", "viola", "violet", "walnut", "wasabi", "wheat", "willow", "yarrow", "yew", "yucca",
    "zinnia",
];

pub(super) fn random() -> Result<String> {
    // Submitters on different machines must not repeat each other's choices.
    let mut seed = [0; 8];
    getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("cannot generate a job ID: {e}"))?;
    let mut rng = fastrand::Rng::with_seed(u64::from_le_bytes(seed));
    let adjective = rng.choice(ADJECTIVES).copied().unwrap_or("quiet");
    let plant = rng.choice(PLANTS).copied().unwrap_or("elm");
    Ok(format!("{adjective}-{plant}-{}", rng.u32(100..1000)))
}

#[test]
fn words_are_unique_short_and_plain() -> Result<()> {
    for words in [ADJECTIVES, PLANTS] {
        assert_eq!(words.len(), 200);
        assert!(words.is_sorted_by(|a, b| a < b));
        assert!(words.iter().all(|w| (2..=8).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_lowercase())));
    }
    assert_ne!(random()?, random()?);
    Ok(())
}
