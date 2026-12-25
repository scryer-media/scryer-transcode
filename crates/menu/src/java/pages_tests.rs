use std::cell::Cell;

use scryer_transcode_bdj::{KeySelected, MemoryDisc, Played, StreamChoice, Untried};

use super::super::draw::paint;
use super::super::images::Images;
use super::super::testing::{fill, map, page, rect, screen, step};
use super::*;

const DOWN: (RemoteKey, RemoteKey) = (RemoteKey::Down, RemoteKey::Up);
const RIGHT: (RemoteKey, RemoteKey) = (RemoteKey::Right, RemoteKey::Left);

/// Fills need nothing of a disc.
fn ink(labels: &[Labelled], shown: &Area) -> Option<Picture> {
    paint(labels, shown, &mut Images::of(&MemoryDisc::new()), &|| false).unwrap()
}

fn plan(map: &MenuMap) -> Plan {
    Plan::of(map, &ink, &|| false)
}

fn enter(screen: &mut MenuScreen) -> &mut MenuStep {
    screen.steps.iter_mut().find(|step| step.key == RemoteKey::Enter).unwrap()
}

/// Each item's playlists and place, by playlist.
fn items(page: &Page) -> Vec<(Vec<u32>, Option<Area>)> {
    let mut items: Vec<_> = page.items.iter().map(|item| (item.plays.iter().filter_map(|play| play.number).collect::<Vec<_>>(), item.zone.ok())).collect();
    items.sort_by(|one, two| one.0.cmp(&two.0));
    items
}

#[test]
fn a_list_of_items_is_one_page_with_each_at_its_place() {
    let places: Vec<(Rect, u32)> = (0..5).map(|n| (rect(20, 20 + 50 * n, 100, 30), 10 + n as u32)).collect();
    let plan = plan(&map(page(1, 0, DOWN, &places)));
    assert_eq!(plan.pages.len(), 1);
    let expected: Vec<_> = places.iter().map(|(place, playlist)| (vec![*playlist], Area::of(place))).collect();
    assert_eq!(items(&plan.pages[0]), expected);
}

/// The second item lies two pixels higher than the first, right of it.
#[test]
fn two_items_side_by_side_are_told_apart_along_the_key_that_moves() {
    let places = [(rect(20, 102, 100, 30), 10), (rect(200, 100, 100, 30), 11)];
    let across = plan(&map(page(1, 0, RIGHT, &places)));
    assert_eq!(items(&across.pages[0]), [(vec![10], Area::of(&places[0].0)), (vec![11], Area::of(&places[1].0))]);
    // Down cannot tell which of two beside one another is which.
    let down = plan(&map(page(1, 0, DOWN, &places)));
    assert_eq!(items(&down.pages[0]), [(vec![10], None), (vec![11], None)]);
}

/// A highlight that wraps around says nothing, and neither does one that the
/// walk saw elsewhere.
#[test]
fn an_item_the_evidence_does_not_agree_on_has_no_place() {
    let places = [(rect(20, 100, 100, 30), 10), (rect(200, 100, 100, 30), 11)];
    let mut wraps = page(1, 0, RIGHT, &places);
    wraps[1].steps.push(step(RemoteKey::Right, &[], KeyLed::Screen(0)));
    wraps[0].steps.push(step(RemoteKey::Left, &[], KeyLed::Screen(1)));
    assert_eq!(items(&plan(&map(wraps)).pages[0]), [(vec![10], None), (vec![11], None)]);
    let mut elsewhere = page(1, 0, RIGHT, &places);
    elsewhere[0].highlighted = vec![4];
    elsewhere[1].highlighted = vec![4];
    assert_eq!(items(&plan(&map(elsewhere)).pages[0]), [(vec![10], None), (vec![11], Area::of(&places[1].0))]);
}

/// Three items that each change the same preview when they are chosen: the
/// preview is no one's place. Where nothing else changes, none has one.
#[test]
fn an_item_with_no_known_place_has_none_and_not_the_page() {
    let mut previews = Vec::new();
    for n in 0..3_usize {
        let mut shown = screen(vec![fill(1, rect(0, 0, 400, 300)), fill(2, rect(0, 0, 9, 9)), fill(100 + n as u32, rect(200, 50, 150, 150))]);
        if n < 2 {
            shown.steps.push(step(RemoteKey::Down, &[], KeyLed::Screen(n + 1)));
        }
        shown.steps.push(step(RemoteKey::Enter, &[10 + n as u32], KeyLed::Screen(n)));
        previews.push(shown);
    }
    // Something of its own over the whole page is no place either.
    let whole = |n: u32| {
        let mut shown = screen(vec![fill(1, rect(0, 0, 9, 9)), fill(2, rect(9, 0, 9, 9)), fill(100 + n, rect(0, 0, 400, 300))]);
        shown.steps.push(step(RemoteKey::Right, &[], KeyLed::Screen(1 - n as usize)));
        shown.steps.push(step(RemoteKey::Enter, &[20 + n], KeyLed::Screen(n as usize)));
        shown
    };
    // All of them are still listed.
    for (screens, playlists) in [(previews, vec![10, 11, 12]), (vec![whole(0), whole(1)], vec![20, 21])] {
        let pages = plan(&map(screens)).pages;
        let mut listed: Vec<_> = pages.iter().flat_map(items).collect();
        listed.sort_by(|one, two| one.0.cmp(&two.0));
        assert_eq!(listed, playlists.into_iter().map(|playlist| (vec![playlist], None)).collect::<Vec<_>>());
    }
}

#[test]
fn a_screen_known_in_part_or_untried_settles_no_place() {
    let places: Vec<(Rect, u32)> = (0..4).map(|n| (rect(20, 20 + 50 * n, 100, 30), 10 + n as u32)).collect();
    let mut screens = page(1, 0, DOWN, &places);
    screens[1].more_labels = 1;
    screens[2].untried = Some(Untried::Strayed);
    let plan = plan(&map(screens));
    let zones = items(&plan.pages[0]);
    assert_eq!(zones[0], (vec![10], Area::of(&places[0].0)));
    assert_eq!(zones[1], (vec![11], None));
    assert_eq!(zones[2], (vec![12], None));
    assert_eq!(zones[3], (vec![13], Area::of(&places[3].0)));
}

#[test]
fn plays_are_the_walks_with_what_runs_without_the_item_marked() {
    let places = [(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 11)];
    let mut screens = page(1, 0, DOWN, &places);
    for screen in &mut screens {
        screen.playing = Some(77);
    }
    // It comes back to its own screen, behind which 77 runs.
    let played = |playlist| Played { playlist, title: 1, play_item: Some(2), mark: Some(3), choice: StreamChoice::default(), selected: KeySelected::default() };
    enter(&mut screens[0]).plays = [5, 10, 6, 77, 10].map(played).to_vec();
    let mut map = map(screens);
    map.startup = vec![5];
    map.background = vec![6];
    let plan = plan(&map);
    let item = plan.pages[0].items.iter().find(|item| item.screen == 0).unwrap();
    let play = |playlist, at_startup, behind_menu| DrawnTarget {
        item: Some(2),
        mark: Some(3),
        at_startup,
        behind_menu,
        ..DrawnTarget::new(DrawnTargetKind::Playlist, Some(playlist))
    };
    assert_eq!(item.plays, [play(5, true, false), play(10, false, false), play(6, false, true), play(77, false, true), play(10, false, false)]);
    assert_eq!(item.page, Some(0));
    // The same where the key left the screen as it was.
    enter(&mut map.screens[0]).led = KeyLed::Stayed;
    let item = Plan::of(&map, &ink, &|| false).pages[0].items.iter().find(|item| item.screen == 0).cloned().unwrap();
    assert!(item.plays[3].behind_menu && item.page.is_none());
}

#[test]
fn an_item_whose_plays_are_not_all_known_is_listed_with_none() {
    let places = [(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 11)];
    let mut screens = page(1, 0, DOWN, &places);
    enter(&mut screens[1]).more_plays = 1;
    let plan = plan(&map(screens));
    let item = plan.pages[0].items.iter().find(|item| item.screen == 1).unwrap();
    assert_eq!((item.plays.len(), item.page, item.is_known, item.zone.ok()), (0, None, false, Area::of(&places[1].0)));
}

/// The first screen looks the same as the second and is asleep.
#[test]
fn a_screen_that_woke_is_the_one_it_woke_to() {
    let places = [(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 11)];
    let mut screens = page(1, 1, DOWN, &places);
    let mut asleep = screens[0].clone();
    asleep.steps = vec![step(RemoteKey::Down, &[], KeyLed::Woke(1)), step(RemoteKey::Enter, &[], KeyLed::Woke(1))];
    screens.insert(0, asleep);
    let plan = plan(&map(screens));
    assert_eq!(plan.pages.len(), 1);
    assert_eq!(plan.pages[0].screens, [1, 2]);
    assert_eq!(items(&plan.pages[0]), [(vec![10], Area::of(&places[0].0)), (vec![11], Area::of(&places[1].0))]);
}

/// A page to choose a language on, then the same list of episodes in each:
/// the same picture and the same plays. The third plays something else.
fn languages(third: u32) -> MenuMap {
    let choices: Vec<(Rect, u32)> = (0..3).map(|n| (rect(20, 20 + 50 * n, 100, 30), 0)).collect();
    let mut screens = page(1, 0, DOWN, &choices);
    for (n, screen) in screens.iter_mut().enumerate() {
        *enter(screen) = step(RemoteKey::Enter, &[], KeyLed::Screen(3 + 2 * n));
    }
    for n in 0..3 {
        let last = if n == 2 { third } else { 11 };
        let mut list = page(0x50, 3 + 2 * n, DOWN, &[(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), last)]);
        // Lettering of its own.
        list.iter_mut().for_each(|screen| screen.labels.push(fill(0x900 + n as u32, rect(300, 10, 20, 20))));
        screens.extend(list);
    }
    map(screens)
}

#[test]
fn copies_of_a_page_are_kept_once_and_never_one_that_plays_something_else() {
    let same = plan(&languages(11));
    assert_eq!(same.pages.len(), 2);
    assert!(same.pages[0].items.iter().all(|item| item.page == Some(1)));
    let other = plan(&languages(12));
    assert_eq!(other.pages.len(), 3);
    let mut to: Vec<_> = other.pages[0].items.iter().map(|item| (item.screen, item.page)).collect();
    to.sort_unstable();
    assert_eq!(to, [(0, Some(1)), (1, Some(1)), (2, Some(2))]);
    assert_eq!(items(&other.pages[2]).iter().map(|(plays, _)| plays[0]).collect::<Vec<_>>(), [10, 12]);
}

/// The way to a page that plays something is kept, a page that leads nowhere
/// is not, and what names a page names it by its new place.
#[test]
fn pages_that_lead_to_nothing_played_are_left_out_and_the_rest_renumbered() {
    let mut screens = page(1, 0, DOWN, &[(rect(20, 20, 100, 30), 0), (rect(20, 100, 100, 30), 0)]);
    *enter(&mut screens[0]) = step(RemoteKey::Enter, &[], KeyLed::Screen(2));
    *enter(&mut screens[1]) = step(RemoteKey::Enter, &[], KeyLed::Screen(3));
    let mut nothing = screen(vec![fill(0x700, rect(0, 0, 400, 300))]);
    nothing.steps.push(step(RemoteKey::Enter, &[], KeyLed::Screen(0)));
    screens.push(nothing);
    let mut list = page(0x50, 3, DOWN, &[(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 11)]);
    list[1].steps.push(step(RemoteKey::Right, &[], KeyLed::Screen(5)));
    screens.extend(list);
    let mut next = page(0x80, 5, DOWN, &[(rect(20, 20, 100, 30), 12), (rect(20, 100, 100, 30), 13)]);
    next[0].steps.push(step(RemoteKey::Left, &[], KeyLed::Screen(4)));
    screens.extend(next);
    let plan = plan(&map(screens));
    assert_eq!(plan.pages.iter().map(|page| page.screens[0]).collect::<Vec<_>>(), [0, 3, 5]);
    let leads: Vec<_> = plan.pages[0].items.iter().map(|item| (item.screen, item.page)).collect();
    assert!(leads.contains(&(0, None)) && leads.contains(&(1, Some(1))), "{leads:?}");
    assert_eq!(plan.pages[1].links, [None, Some(2), None, None]);
    assert_eq!(plan.pages[2].links, [Some(1), None, None, None]);
    // Without the second, the third is still a page: the walk was there.
    let few = plan.only(&[true, false, true]);
    assert_eq!(few.pages.iter().map(|page| page.screens[0]).collect::<Vec<_>>(), [5]);
    assert_eq!(few.pages[0].links, [None; 4]);
}

/// Thousands of things of its own on each screen of a full page: they are
/// counted, and not compared with one another.
#[test]
fn a_screen_of_too_many_things_is_not_compared() {
    let crowded = |n: usize| {
        let mut labels = vec![fill(1, rect(0, 0, 400, 300)); 1];
        labels.extend((0..1_000).map(|k| fill(0x1000 + k, rect((k % 40) as i32 * 10, (k / 40) as i32 * 10, 5, 5))));
        labels.extend((0..900).map(|k| fill(0x10_0000 + (n * 1_000 + k as usize) as u32, rect((k % 40) * 10, (k / 40) * 10, 1, 1))));
        let mut screen = screen(labels);
        if n + 1 < 64 {
            screen.steps.push(step(RemoteKey::Down, &[], KeyLed::Screen(n + 1)));
        }
        screen.steps.push(step(RemoteKey::Enter, &[n as u32], KeyLed::Screen(n)));
        screen
    };
    let map = map((0..64).map(crowded).collect());
    let asked = Cell::new(0_u32);
    let plan = Plan::of(&map, &ink, &|| {
        asked.set(asked.get() + 1);
        false
    });
    assert_eq!(plan.pages.len(), 1);
    assert!(plan.pages[0].items.iter().all(|item| item.zone.is_err()));
    assert!(asked.get() >= 64, "each screen asks: {}", asked.get());
}

#[test]
fn a_plan_that_is_late_ends_and_says_so() {
    let places = [(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 11)];
    let plan = Plan::of(&map(page(1, 0, DOWN, &places)), &ink, &|| true);
    assert!(plan.late && plan.pages.is_empty());
}

#[test]
fn a_menu_of_more_pages_than_a_frame_has_says_so() {
    let screens = (0..MAX_PAGES + 1).map(|n| {
        let mut screen = screen(vec![fill(n as u32, rect(0, 0, 400, 300))]);
        screen.steps.push(step(RemoteKey::Enter, &[n as u32], KeyLed::Playback));
        screen
    });
    let plan = plan(&map(screens.collect()));
    assert!(plan.more);
    assert_eq!(plan.pages.len(), MAX_PAGES);
}

/// Two items above one another, each drawn one way when it is chosen and
/// another when it is not. Down and Up both lead to the other one.
fn stacked() -> (MenuMap, [Rect; 2]) {
    let places = [rect(100, 100, 100, 30), rect(100, 150, 100, 30)];
    let mut screens = page(1, 0, DOWN, &[(places[0], 10), (places[1], 11)]);
    screens[0].steps.push(step(RemoteKey::Up, &[], KeyLed::Screen(1)));
    screens[1].steps.push(step(RemoteKey::Down, &[], KeyLed::Screen(0)));
    screens.iter_mut().for_each(|screen| screen.highlighted = vec![3, 4]);
    (map(screens), places)
}

/// Both items' pictures fill the same place on both screens, and only the
/// chosen one's has a figure in its corner.
#[test]
fn of_two_items_the_one_with_a_mark_drawn_on_it_is_chosen() {
    let (mut map, places) = stacked();
    assert_eq!(items(&plan(&map).pages[0]), [(vec![10], None), (vec![11], None)]);
    let places = places.map(|place| Area::of(&place));
    let draw = |map: &mut MenuMap, marked: &dyn Fn(usize, usize) -> bool| {
        for (chosen, screen) in map.screens.iter_mut().enumerate() {
            for item in 0..2 {
                // The place is the picture's, and what is seen the letters.
                let label = &mut screen.labels[3 + item];
                let Rect { x, y, .. } = label.place;
                label.seen = vec![rect(x + 30, y, 60, 30)];
                if marked(chosen, item) {
                    label.seen.push(rect(x, y + 10, 20, 20));
                }
            }
        }
    };
    draw(&mut map, &|chosen, item| chosen == item);
    assert_eq!(items(&plan(&map).pages[0]), [(vec![10], places[0]), (vec![11], places[1])]);
    // A mark on one item only, chosen or not, or on every one tells nothing.
    for marked in [&(|_: usize, item: usize| item == 0) as &dyn Fn(usize, usize) -> bool, &|_, _| true, &|chosen, item| chosen == 0 && item == 0] {
        draw(&mut map, marked);
        assert!(plan(&map).pages[0].items.iter().all(|item| item.zone == Err(Unplaced::SeveralParts)));
    }
    // Neither does one the keys speak against, nor do they.
    draw(&mut map, &|chosen, item| chosen != item);
    map.screens[0].steps.retain(|step| step.key != RemoteKey::Up);
    map.screens[1].steps.retain(|step| step.key != RemoteKey::Down);
    assert!(plan(&map).pages[0].items.iter().all(|item| item.zone == Err(Unplaced::Disagreement)));
    draw(&mut map, &|chosen, item| chosen == item);
    assert_eq!(items(&plan(&map).pages[0]), [(vec![10], places[0]), (vec![11], places[1])]);
}

/// A mark of its own beside the item, too far from it to be one part with it.
#[test]
fn a_mark_beside_one_of_two_items_is_part_of_that_item() {
    let (mut map, places) = stacked();
    for (chosen, screen) in map.screens.iter_mut().enumerate() {
        screen.labels.push(fill(0x77, rect(60, places[chosen].y + 5, 20, 20)));
        screen.highlighted.push(5);
    }
    let around = |n: usize| Area::of(&rect(60, places[n].y, 140, 30));
    assert_eq!(items(&plan(&map).pages[0]), [(vec![10], around(0)), (vec![11], around(1))]);
}

/// Pages of two pictures each, one after the other, with a list beside them
/// that shows which page it is. The screens are as alike as one page's.
#[test]
fn what_the_walk_saw_highlighted_tells_the_item_from_what_names_the_page() {
    let mut screens = Vec::new();
    for n in 0..4_usize {
        let (set, at) = (n / 2, n % 2);
        let mut labels: Vec<Labelled> = (0..8).map(|k| fill(1 + k, rect(10 * k as i32, 280, 9, 9))).collect();
        labels.push(fill(0x40 + set as u32, rect(10, 50 + 40 * set as i32, 40, 20)));
        labels.extend((0..2).map(|k| fill(0x50 + (2 * set + k) as u32 + 0x100 * u32::from(k == at), rect(200, 50 + 80 * k as i32, 100, 60))));
        let mut shown = screen(labels);
        shown.highlighted = vec![9 + at];
        if n < 3 {
            shown.steps.push(step(RemoteKey::Down, &[], KeyLed::Screen(n + 1)));
        }
        if n > 0 {
            shown.steps.push(step(RemoteKey::Up, &[], KeyLed::Screen(n - 1)));
        }
        shown.steps.push(step(RemoteKey::Enter, &[10 + n as u32], KeyLed::Playback));
        screens.push(shown);
    }
    let plan = plan(&map(screens));
    let mut listed: Vec<_> = plan.pages.iter().flat_map(items).collect();
    listed.sort_by(|one, two| one.0.cmp(&two.0));
    let pictures = [0, 1].map(|at| Area::of(&rect(200, 50 + 80 * at, 100, 60)));
    assert_eq!(listed, (0..4).map(|n| (vec![10 + n as u32], pictures[n % 2])).collect::<Vec<_>>());
}

/// The item of a list opens a panel with one item of its own; the list's
/// stays lit another way, and every key leads back to it.
#[test]
fn an_item_that_another_one_opened_is_not_at_the_other_ones_place() {
    let (listed, panel) = (rect(20, 100, 100, 30), rect(200, 50, 150, 200));
    let mut list = screen(vec![fill(1, rect(0, 0, 400, 300)), fill(2, listed)]);
    list.highlighted = vec![1];
    list.steps = vec![step(RemoteKey::Right, &[], KeyLed::Screen(1)), step(RemoteKey::Enter, &[], KeyLed::Screen(1))];
    let mut opened = screen(vec![fill(1, rect(0, 0, 400, 300)), fill(3, listed), fill(4, panel), fill(5, rect(210, 60, 50, 20))]);
    opened.highlighted = vec![1, 2, 3];
    opened.steps = [RemoteKey::Left, RemoteKey::Right].map(|key| step(key, &[], KeyLed::Screen(0))).to_vec();
    opened.steps.push(step(RemoteKey::Enter, &[10], KeyLed::Playback));
    let find = |list: &MenuScreen| {
        let pages = plan(&map(vec![list.clone(), opened.clone()])).pages;
        pages.iter().flat_map(|page| &page.items).find(|item| !item.plays.is_empty()).unwrap().zone
    };
    assert_eq!(Ok(find(&list).unwrap()), Area::of(&panel).ok_or(()));
    // Without that, any of the parts may be it.
    list.steps.pop();
    assert_eq!(find(&list), Err(Unplaced::SeveralParts));
}

/// Several pages have the same first item at the same place, lit alike, and
/// the keys lead from one to the other. All else on them is their own.
#[test]
fn an_item_lit_alike_on_the_page_beside_it_keeps_its_place() {
    let places = [(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 11), (rect(20, 180, 100, 30), 12)];
    let mut screens = page(0x30, 0, DOWN, &places);
    screens.extend(page(0x60, 3, DOWN, &places.map(|(place, plays)| (place, plays + 10))));
    let lit = fill(0x99, places[0].0);
    for first in [0, 3] {
        screens[first].labels[3] = lit.clone();
        screens[first].highlighted = vec![0, 1, 2];
        screens[first].steps.push(step(RemoteKey::Right, &[], KeyLed::Screen(3 - first)));
        screens[first + 1].highlighted = vec![4];
        screens[first + 2].highlighted = vec![5];
    }
    let of = |screens: &[MenuScreen]| items(&plan(&map(screens.to_vec())).pages[0]);
    let expected: Vec<_> = places.iter().map(|(place, plays)| (vec![*plays], Area::of(place))).collect();
    assert_eq!(of(&screens), expected);
    // Seen highlighted on that screen alone, something else may be the item.
    screens[0].labels.push(fill(0x88, rect(300, 20, 50, 50)));
    screens[0].highlighted.push(6);
    assert_eq!(of(&screens)[1..], expected[1..]);
    assert_ne!(of(&screens)[0].1, expected[0].1);
}

/// Rows of an emblem and a button whose edges overlap by a little.
#[test]
fn an_item_of_two_parts_may_touch_the_next_row() {
    let row = |n: i32| (rect(20, 20 + 40 * n, 40, 43), rect(200, 35 + 40 * n, 100, 20));
    let screens = (0..6_usize).map(|chosen| {
        let mut labels = vec![fill(1, rect(0, 0, 400, 300)), fill(2, rect(0, 0, 9, 9)), fill(3, rect(9, 0, 9, 9)), fill(4, rect(18, 0, 9, 9))];
        for n in 0..6 {
            let (emblem, button) = row(n as i32);
            let lit = 0x100 * u32::from(n == chosen);
            labels.extend([fill(lit + 0x10 + n as u32, emblem), fill(lit + 0x20 + n as u32, button)]);
        }
        let mut shown = screen(labels);
        shown.highlighted = vec![4 + 2 * chosen, 5 + 2 * chosen];
        if chosen < 5 {
            shown.steps.push(step(RemoteKey::Down, &[], KeyLed::Screen(chosen + 1)));
        }
        shown.steps.push(step(RemoteKey::Enter, &[10 + chosen as u32], KeyLed::Playback));
        shown
    });
    let plan = plan(&map(screens.collect()));
    let around = |n: i32| Area::of(&rect(20, 20 + 40 * n, 280, 43));
    assert_eq!(items(&plan.pages[0]), (0..6).map(|n| (vec![10 + n as u32], around(n))).collect::<Vec<_>>());
}

#[test]
fn an_item_with_no_place_that_only_repeats_a_way_is_not_listed() {
    let item = |zone: Option<Area>, plays: &[u32], page, is_known| Item {
        screen: 0,
        resting: None,
        zone: zone.ok_or(Unplaced::SeveralParts),
        plays: plays.iter().map(|&playlist| DrawnTarget::new(DrawnTargetKind::Playlist, Some(playlist))).collect(),
        page,
        is_known,
    };
    let at = Area::of(&rect(20, 20, 100, 30));
    let kept = [
        item(at, &[], Some(2), true),
        // Opens a page nothing else here does.
        item(None, &[], Some(4), true),
        // What plays is always listed, and that something is not known once.
        item(None, &[10], Some(2), true),
        item(None, &[10], Some(2), true),
        item(None, &[], None, false),
    ];
    let mut page = Page { screens: vec![0], items: kept.to_vec(), links: [Some(3), None, None, None] };
    // The page a placed item opens, the one an arrow key does, this one
    // itself, and what was listed before.
    for (page_to, is_known) in [(Some(2), true), (Some(3), true), (Some(1), true), (Some(4), true), (None, true), (None, false)] {
        page.items.push(item(None, &[], page_to, is_known));
    }
    page.tidy(1);
    assert_eq!(page.items, kept);
}

/// One list on several pages, whose first and last items lead to the page
/// before and after, and around from the last page to the first.
#[test]
fn an_item_is_on_the_page_that_shows_it() {
    let sets = [3_usize, 3, 2, 3];
    let all: Vec<(usize, usize)> = sets.iter().enumerate().flat_map(|(set, count)| (0..*count).map(move |at| (set, at))).collect();
    let count = all.len();
    for start in 0..count {
        // The menu opens with the item `start`.
        let number = |n: usize| (n + count - start) % count;
        let mut screens = vec![screen(Vec::new()); count];
        for (n, (set, at)) in all.iter().copied().enumerate() {
            let mut labels: Vec<Labelled> = (0..8).map(|k| fill(1 + k, rect(10 * k as i32, 280, 9, 9))).collect();
            labels.push(fill(0x40, rect(10, 50 + 40 * set as i32, 10, 10)));
            labels.extend((0..sets[set]).map(|k| fill(0x50 + (3 * set + k) as u32 + 0x100 * u32::from(k == at), rect(200, 20 + 80 * k as i32, 100, 60))));
            let mut shown = screen(labels);
            shown.highlighted = vec![9 + at];
            shown.steps = vec![
                step(RemoteKey::Down, &[], KeyLed::Screen(number((n + 1) % count))),
                step(RemoteKey::Up, &[], KeyLed::Screen(number((n + count - 1) % count))),
                step(RemoteKey::Enter, &[10 + n as u32], KeyLed::Playback),
            ];
            screens[number(n)] = shown;
        }
        let plan = plan(&map(screens));
        let mut seen = 0;
        for page in &plan.pages {
            let listed: Vec<usize> = page.items.iter().flat_map(|item| &item.plays).map(|play| play.number.unwrap() as usize - 10).collect();
            assert!(listed.iter().all(|n| all[*n].0 == all[listed[0]].0), "from {start}: {listed:?}");
            for item in &page.items {
                let at = all[item.plays[0].number.unwrap() as usize - 10].1;
                assert!(item.zone.is_err() || item.zone.ok() == Area::of(&rect(200, 20 + 80 * at as i32, 100, 60)));
            }
            seen += listed.len();
        }
        assert_eq!((plan.pages.len(), seen), (sets.len(), count), "from {start}");
    }
}

/// The first item plays 10 with `one` selected and the second with `two`.
fn selecting(one: Played, two: Played) -> MenuMap {
    let places = [(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 11)];
    let mut screens = page(1, 0, DOWN, &places);
    enter(&mut screens[0]).plays = vec![one];
    enter(&mut screens[1]).plays = vec![two];
    map(screens)
}

fn playing(audio: Option<u32>, subtitle: Option<u32>, angle: Option<u32>) -> Played {
    Played { playlist: 10, title: 1, play_item: None, mark: None, choice: StreamChoice::default(), selected: KeySelected { audio, subtitle, angle } }
}

#[test]
fn a_play_carries_the_streams_and_the_angle_its_item_selected() {
    let plan = plan(&selecting(playing(Some(2), Some(5), Some(3)), playing(None, None, None)));
    let mut items: Vec<_> = plan.pages[0].items.iter().collect();
    items.sort_by_key(|item| item.screen);
    let play = |audio, subtitle, angle| DrawnTarget { audio, subtitle, angle, ..DrawnTarget::new(DrawnTargetKind::Playlist, Some(10)) };
    assert_eq!(items[0].plays, [play(Some(2), Some(5), Some(3))]);
    assert_eq!(items[1].plays, [play(None, None, None)]);
}

#[test]
fn copies_of_a_page_whose_items_select_other_streams_are_both_kept() {
    let pages = |played: Played| {
        let mut map = languages(11);
        enter(&mut map.screens[7]).plays = vec![Played { playlist: 10, ..played }];
        plan(&map).pages.len()
    };
    assert_eq!(pages(playing(None, None, None)), 2);
    for played in [playing(Some(2), None, None), playing(None, Some(2), None), playing(None, None, Some(2))] {
        assert_eq!(pages(played), 3);
    }
    // What only was in force is no difference.
    let mut in_force = playing(None, None, None);
    in_force.choice.audio = Some(2);
    assert_eq!(pages(in_force), 2);
}
