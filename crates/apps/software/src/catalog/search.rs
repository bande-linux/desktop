use bande_search::{Query, SUBSTRING, fold};

use crate::catalog::component::Component;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Summary,
    Keyword,
    Name,
}

fn rank(query: &Query, app: &Component, described: bool) -> Option<(Field, u32)> {
    let loose = |text: &str| query.score(&fold(text)).filter(|score| *score >= SUBSTRING);
    let named = query
        .score(&fold(&app.name))
        .map(|score| (Field::Name, score));
    if !described {
        return named;
    }
    named
        .or_else(|| {
            app.keywords
                .iter()
                .filter_map(|keyword| loose(keyword))
                .max()
                .map(|score| (Field::Keyword, score))
        })
        .or_else(|| loose(&app.summary).map(|score| (Field::Summary, score)))
}

pub fn search(apps: &[Component], text: &str, described: bool) -> Vec<usize> {
    let Some(query) = Query::new(text) else {
        return (0..apps.len()).collect();
    };
    let mut ranked: Vec<_> = apps
        .iter()
        .enumerate()
        .filter_map(|(index, app)| {
            rank(&query, app, described).map(|rank| (rank, &app.name, index))
        })
        .collect();
    ranked.sort_by(|(left, a, _), (right, b, _)| right.cmp(left).then_with(|| a.cmp(b)));
    ranked.into_iter().map(|(_, _, index)| index).collect()
}
