use std::ffi::c_void;
use std::ptr;

use foundation::geometry::NSPoint;
use objc::object::Id;
use objc::sel::Sel;

use crate::define::{class_methods, methods};
use crate::props::{self, properties};

#[repr(C)]
pub struct Menu {
    isa: *const c_void,
    title: Id,
    /// A mutable `NSArray` of items, made on first use.
    items: Id,
    /// Unretained, as every AppKit delegate is.
    delegate: Id,
    /// The item this menu is the submenu of. `-supermenu` answers that item's
    /// menu rather than the item, so it follows the item when it moves.
    supermenu: Id,
    /// `-autoenablesItems`, inverted so that a fresh menu's zero is AppKit's
    /// `YES`.
    no_autoenable: usize,
}

#[repr(C)]
pub struct MenuItem {
    isa: *const c_void,
    title: Id,
    submenu: Id,
    /// Unretained: a target owns the item, not the other way round.
    target: Id,
    key_equivalent: Id,
    menu: Id,
    action: Sel,
    tag: isize,
    state: isize,
    enabled: usize,
    hidden: usize,
    /// Set only by `+separatorItem`. A separator is an ordinary item as far as
    /// this bookkeeping goes; what makes it one is that it answers
    /// `-isSeparatorItem`, which is how a caller walking a menu tells a divider
    /// from something it should read a title off.
    separator: usize,
    /// Kept rather than ignored, because a caller that sets a key equivalent's
    /// modifiers reads them back to build its own shortcut table.
    modifier_mask: usize,
    tool_tip: Id,
    image: Id,
    /// A custom view for the item. Kept, and not drawn: the item's title is
    /// shown in its place.
    view: Id,
    /// `-isAlternate`: shown only while its extra modifier is held, which a
    /// menu here never does, so an alternate is never shown.
    alternate: usize,
    indentation: isize,
    /// `-representedObject`, retained.
    represented: Id,
    /// `-allowsKeyEquivalentWhenHidden`.
    key_equivalent_when_hidden: usize,
    /// The inverse of `-allowsAutomaticKeyEquivalentLocalization`, so that a
    /// new item has the default YES. Kept and not acted on: key equivalents
    /// here are matched by character, with no keyboard-layout remapping to
    /// turn off.
    no_key_equivalent_localization: usize,
    no_key_equivalent_mirroring: usize,
}

pub const MENU_INSTANCE_SIZE: usize = size_of::<Menu>();
pub const ITEM_INSTANCE_SIZE: usize = size_of::<MenuItem>();

fn menu_of<'a>(receiver: Id) -> &'a mut Menu {
    // SAFETY: a menu of this crate's.
    unsafe { &mut *(receiver as *mut Menu) }
}

fn item_of<'a>(receiver: Id) -> &'a mut MenuItem {
    // SAFETY: a menu item of this crate's.
    unsafe { &mut *(receiver as *mut MenuItem) }
}

/// The item list, made on first use.
fn items_of(receiver: Id) -> &'static mut corefoundation::collections::ArrayContents {
    let menu = menu_of(receiver);
    if menu.items.is_null() {
        let array = corefoundation::collections::new_array(
            &[],
            corefoundation::callbacks::Policy::from_type_callbacks(),
            true,
        );
        menu.items = array as Id;
    }
    // SAFETY: an array this function made.
    unsafe { corefoundation::collections::array(menu.items as *const c_void) }
        .expect("the array this function just made")
}

unsafe extern "C" fn init_with_title(receiver: Id, _sel: Sel, title: Id) -> Id {
    menu_of(receiver).title = objc::arc::retain(title);
    receiver
}

unsafe extern "C" fn menu_title(receiver: Id, _sel: Sel) -> Id {
    menu_of(receiver).title
}

unsafe extern "C" fn set_menu_title(receiver: Id, _sel: Sel, title: Id) {
    let menu = menu_of(receiver);
    objc::arc::release(menu.title);
    menu.title = objc::arc::retain(title);
}

/// `-itemArray`: the items now, which a caller may go through while it takes
/// them out of the menu.
unsafe extern "C" fn menu_items(receiver: Id, _sel: Sel) -> Id {
    let items: Vec<Id> = items_of(receiver).values.iter().map(|i| *i as Id).collect();
    crate::collection::array(&items)
}

/// `-setItemArray:`, and the `NSMenuItems` key a nib carries.
unsafe extern "C" fn set_menu_items(receiver: Id, _sel: Sel, items: Id) {
    let list = items_of(receiver);
    list.values.clear();
    // SAFETY: null or an array.
    let Some(source) = (unsafe { corefoundation::collections::array(items as *const c_void) })
    else {
        return;
    };
    for value in source.values.clone() {
        list.values.push(list.policy.retain(value));
        item_of(value as Id).menu = receiver;
    }
}

unsafe extern "C" fn number_of_items(receiver: Id, _sel: Sel) -> isize {
    items_of(receiver).values.len() as isize
}

unsafe extern "C" fn item_at_index(receiver: Id, _sel: Sel, index: isize) -> Id {
    let list = items_of(receiver);
    match corefoundation::collections::at(index, list.values.len()) {
        Some(at) => list.values[at] as Id,
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn add_item(receiver: Id, _sel: Sel, item: Id) {
    if item.is_null() {
        return;
    }
    let list = items_of(receiver);
    list.values.push(list.policy.retain(item as *const c_void));
    item_of(item).menu = receiver;
}

unsafe extern "C" fn insert_item(receiver: Id, _sel: Sel, item: Id, index: isize) {
    if item.is_null() {
        return;
    }
    let list = items_of(receiver);
    let at = (index.max(0) as usize).min(list.values.len());
    let retained = list.policy.retain(item as *const c_void);
    list.values.insert(at, retained);
    item_of(item).menu = receiver;
}

/// Take the item at `at` out of the menu, which then no longer owns it.
fn detach(receiver: Id, at: usize) {
    let list = items_of(receiver);
    let value = list.values.remove(at);
    let item = item_of(value as Id);
    if item.menu == receiver {
        item.menu = std::ptr::null_mut();
    }
    list.policy.release(value);
}

/// The item of `menu` that sends `action` to `target`, or null.
pub(crate) fn item_sending(menu: Id, action: Sel, target: Id) -> Id {
    if !is_menu(menu) {
        return std::ptr::null_mut();
    }
    items_of(menu)
        .values
        .iter()
        .map(|value| *value as Id)
        .find(|item| {
            is_menu_item(*item) && {
                let item = item_of(*item);
                item.action == action && item.target == target
            }
        })
        .unwrap_or(std::ptr::null_mut())
}

unsafe extern "C" fn remove_item(receiver: Id, sel: Sel, item: Id) {
    // SAFETY: `-indexOfItem:` is `NSInteger (id, SEL, id)`.
    let at = unsafe { index_of_item(receiver, sel, item) };
    if at >= 0 {
        detach(receiver, at as usize);
    }
}

unsafe extern "C" fn remove_item_at_index(receiver: Id, _sel: Sel, index: isize) {
    let list = items_of(receiver);
    if let Some(at) = corefoundation::collections::at(index, list.values.len()) {
        detach(receiver, at);
    }
}

unsafe extern "C" fn remove_all_items(receiver: Id, _sel: Sel) {
    while !items_of(receiver).values.is_empty() {
        detach(receiver, items_of(receiver).values.len() - 1);
    }
}

/// The index of this menu's first item that `wanted` accepts, or -1.
fn index_where(receiver: Id, wanted: impl Fn(&MenuItem) -> bool) -> isize {
    items_of(receiver)
        .values
        .iter()
        .position(|item| wanted(item_of(*item as Id)))
        .map_or(-1, |at| at as isize)
}

unsafe extern "C" fn index_of_item(receiver: Id, _sel: Sel, item: Id) -> isize {
    index_where(receiver, |i| ptr::eq(i, item as *const MenuItem))
}

unsafe extern "C" fn index_of_item_with_tag(receiver: Id, _sel: Sel, tag: isize) -> isize {
    index_where(receiver, |i| i.tag == tag)
}

unsafe extern "C" fn index_of_item_with_submenu(receiver: Id, _sel: Sel, submenu: Id) -> isize {
    index_where(receiver, |i| i.submenu == submenu)
}

/// `-indexOfItemWithTarget:andAction:`, where a null action is any action.
unsafe extern "C" fn index_of_item_with_target(
    receiver: Id,
    _sel: Sel,
    target: Id,
    action: Sel,
) -> isize {
    index_where(receiver, |i| {
        i.target == target && (action.is_null() || i.action == action)
    })
}

unsafe extern "C" fn index_of_item_with_represented(receiver: Id, _sel: Sel, object: Id) -> isize {
    let is_equal = objc::sel::get("isEqual:");
    index_where(receiver, |i| {
        i.represented == object
            || !object.is_null()
                && !i.represented.is_null()
                // SAFETY: `BOOL (id, SEL, id)` on two live objects.
                && unsafe { objc::msg_send!(i.represented, is_equal, object => Id; u8) } != 0
    })
}

/// `-itemWithTag:`, searching this menu and then its submenus.
///
/// Recursive, as Apple's is: a program tags an item deep in the hierarchy and
/// looks for it from the main menu.
unsafe extern "C" fn item_with_tag(receiver: Id, sel: Sel, tag: isize) -> Id {
    for value in items_of(receiver).values.clone() {
        let item = value as Id;
        if item_of(item).tag == tag {
            return item;
        }
        let submenu = item_of(item).submenu;
        if !submenu.is_null() {
            // SAFETY: `-itemWithTag:` is `id (id, SEL, NSInteger)`.
            let found = unsafe { item_with_tag(submenu, sel, tag) };
            if !found.is_null() {
                return found;
            }
        }
    }
    std::ptr::null_mut()
}

/// `-itemWithTitle:`, which is **not** recursive - unlike `-itemWithTag:` above.
///
/// Apple's searches this menu's own items only, and the difference is not an
/// oversight in either place: a tag is unique across a hierarchy by convention
/// and a title is not, so a recursive search by title would answer with an item
/// from a submenu the caller was not asking about.
unsafe extern "C" fn item_with_title(receiver: Id, _sel: Sel, title: Id) -> Id {
    // SAFETY: null or an `NSString`.
    let wanted = unsafe { foundation::string::bytes(title) };
    for value in items_of(receiver).values.clone() {
        let item = value as Id;
        // SAFETY: an item of this menu, whose title is null or an `NSString`.
        if unsafe { foundation::string::bytes(item_of(item).title) } == wanted {
            return item;
        }
    }
    std::ptr::null_mut()
}

/// `-indexOfItemWithTitle:`, the same search reported as a position.
unsafe extern "C" fn index_of_item_with_title(receiver: Id, sel: Sel, title: Id) -> isize {
    // SAFETY: `-itemWithTitle:` is `id (id, SEL, id)`.
    let found = unsafe { item_with_title(receiver, sel, title) };
    match found.is_null() {
        true => -1,
        // SAFETY: `-indexOfItem:` is `NSInteger (id, SEL, id)`, and `found` is
        // an item of this menu.
        false => unsafe { index_of_item(receiver, sel, found) },
    }
}

unsafe extern "C" fn menu_delegate(receiver: Id, _sel: Sel) -> Id {
    menu_of(receiver).delegate
}

unsafe extern "C" fn set_menu_delegate(receiver: Id, _sel: Sel, value: Id) {
    menu_of(receiver).delegate = value;
}

unsafe extern "C" fn supermenu(receiver: Id, _sel: Sel) -> Id {
    match menu_of(receiver).supermenu {
        holder if holder.is_null() => holder,
        holder => item_of(holder).menu,
    }
}

unsafe extern "C" fn init_item(
    receiver: Id,
    _sel: Sel,
    title: Id,
    action: Sel,
    key_equivalent: Id,
) -> Id {
    let item = item_of(receiver);
    item.title = objc::arc::retain(title);
    item.action = action;
    item.key_equivalent = objc::arc::retain(key_equivalent);
    item.enabled = 1;
    item.modifier_mask = crate::keymap::flags::COMMAND as usize;
    receiver
}

/// `-init`: an enabled item whose key equivalent, once set, takes Command -
/// AppKit's defaults, which a nib and `-initWithTitle:...` both assume.
unsafe extern "C" fn init_plain_item(receiver: Id, _sel: Sel) -> Id {
    let item = item_of(receiver);
    item.enabled = 1;
    item.modifier_mask = crate::keymap::flags::COMMAND as usize;
    receiver
}

unsafe extern "C" fn item_title(receiver: Id, _sel: Sel) -> Id {
    item_of(receiver).title
}

unsafe extern "C" fn set_item_title(receiver: Id, _sel: Sel, title: Id) {
    let item = item_of(receiver);
    objc::arc::release(item.title);
    item.title = objc::arc::retain(title);
}

/// `-setAttributedTitle:`: kept for reading back, and its characters become
/// the title the chrome draws.
/// FIXME (ACCURACY): the attributes are not drawn.
unsafe extern "C" fn set_attributed_title(receiver: Id, sel: Sel, title: Id) {
    // SAFETY: the property setter for `attributedTitle`.
    unsafe { crate::props::set_copied(receiver, sel, title) };
    let string = match title.is_null() {
        true => title,
        // SAFETY: `NSString * (id, SEL)` on an attributed string.
        false => unsafe { objc::msg_send!(title, objc::sel::get("string"); Id) },
    };
    // SAFETY: as `-setTitle:`.
    unsafe { set_item_title(receiver, objc::sel::get("setTitle:"), string) };
}

/// `-[NSMenu font]`: what was set, or the menu font.
unsafe extern "C" fn menu_font(receiver: Id, _sel: Sel) -> Id {
    let set = crate::props::object(receiver, "font");
    if !set.is_null() {
        return set;
    }
    let class = objc::class::lookup(c"NSFont").expect("declared");
    // SAFETY: `id (Class, SEL, CGFloat)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, f64) -> Id = std::mem::transmute(objc::msg::entry());
        f(
            objc::class::ptr(class) as Id,
            objc::sel::get("menuFontOfSize:"),
            0.0,
        )
    }
}

unsafe extern "C" fn item_action(receiver: Id, _sel: Sel) -> Sel {
    item_of(receiver).action
}

unsafe extern "C" fn set_item_action(receiver: Id, _sel: Sel, action: Sel) {
    item_of(receiver).action = action;
}

unsafe extern "C" fn item_target(receiver: Id, _sel: Sel) -> Id {
    item_of(receiver).target
}

unsafe extern "C" fn set_item_target(receiver: Id, _sel: Sel, target: Id) {
    item_of(receiver).target = target;
}

unsafe extern "C" fn item_submenu(receiver: Id, _sel: Sel) -> Id {
    item_of(receiver).submenu
}

unsafe extern "C" fn set_item_submenu(receiver: Id, _sel: Sel, submenu: Id) {
    let item = item_of(receiver);
    if !item.submenu.is_null() && menu_of(item.submenu).supermenu == receiver {
        menu_of(item.submenu).supermenu = std::ptr::null_mut();
    }
    objc::arc::release(item.submenu);
    item.submenu = objc::arc::retain(submenu);
    if !submenu.is_null() {
        menu_of(submenu).supermenu = receiver;
    }
}

unsafe extern "C" fn item_menu(receiver: Id, _sel: Sel) -> Id {
    item_of(receiver).menu
}

unsafe extern "C" fn set_item_menu(receiver: Id, _sel: Sel, menu: Id) {
    item_of(receiver).menu = menu;
}

unsafe extern "C" fn key_equivalent(receiver: Id, _sel: Sel) -> Id {
    item_of(receiver).key_equivalent
}

unsafe extern "C" fn set_key_equivalent(receiver: Id, _sel: Sel, key: Id) {
    let item = item_of(receiver);
    objc::arc::release(item.key_equivalent);
    item.key_equivalent = objc::arc::retain(key);
}

/// `+usesUserKeyEquivalents`, YES until a caller turns it off.
static USES_USER_KEY_EQUIVALENTS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

unsafe extern "C" fn uses_user_key_equivalents(_class: Id, _sel: Sel) -> u8 {
    USES_USER_KEY_EQUIVALENTS.load(std::sync::atomic::Ordering::Relaxed) as u8
}

unsafe extern "C" fn set_uses_user_key_equivalents(_class: Id, _sel: Sel, uses: u8) {
    USES_USER_KEY_EQUIVALENTS.store(uses != 0, std::sync::atomic::Ordering::Relaxed);
}

/// Split an `NSUserKeyEquivalents` value such as `@~s` into its modifier
/// flags and its key. The last character is always the key, so a shortcut on
/// `@` itself survives.
fn parse_user_key_equivalent(value: &str) -> (usize, &str) {
    use crate::keymap::flags;
    let key_start = value.char_indices().last().map_or(0, |(at, _)| at);
    let mut mask = 0;
    let mut start = 0;
    for (at, ch) in value[..key_start].char_indices() {
        let flag = match ch {
            '@' => flags::COMMAND,
            '$' => flags::SHIFT,
            '~' => flags::OPTION,
            '^' => flags::CONTROL,
            _ => break,
        };
        mask |= flag as usize;
        start = at + ch.len_utf8();
    }
    (mask, &value[start..])
}

/// The user's shortcut for this item's title from `NSUserKeyEquivalents`,
/// which is how System Settings' App Shortcuts reach an app.
fn user_key_equivalent_of(receiver: Id) -> Option<(usize, String)> {
    if !USES_USER_KEY_EQUIVALENTS.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let title = item_of(receiver).title;
    let class = objc::class::lookup(c"NSUserDefaults")?;
    let defaults = send_id(objc::class::ptr(class) as Id, "standardUserDefaults");
    if title.is_null() || defaults.is_null() {
        return None;
    }
    let key = foundation::string::from_str("NSUserKeyEquivalents");
    // SAFETY: `-dictionaryForKey:` and `-objectForKey:` are `id (id, SEL, id)`;
    // `-isKindOfClass:` is `BOOL (id, SEL, Class)`.
    let value = unsafe {
        let object: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            std::mem::transmute(objc::msg::entry());
        let kind: unsafe extern "C" fn(Id, Sel, Id) -> u8 = std::mem::transmute(objc::msg::entry());
        let shortcuts = object(defaults, objc::sel::get("dictionaryForKey:"), key);
        let value = match shortcuts.is_null() {
            true => std::ptr::null_mut(),
            false => object(shortcuts, objc::sel::get("objectForKey:"), title),
        };
        let string = objc::class::lookup(c"NSString").map(|class| objc::class::ptr(class) as Id);
        match string {
            Some(string)
                if !value.is_null()
                    && kind(value, objc::sel::get("isKindOfClass:"), string) != 0 =>
            {
                value
            }
            _ => std::ptr::null_mut(),
        }
    };
    objc::arc::release(key);
    if value.is_null() {
        return None;
    }
    let value = string_of(value);
    let (mask, key) = parse_user_key_equivalent(&value);
    (!key.is_empty()).then(|| (mask, key.to_owned()))
}

/// `-userKeyEquivalent`: the key of the user's shortcut, or "" when there is
/// none.
unsafe extern "C" fn user_key_equivalent(receiver: Id, _sel: Sel) -> Id {
    let key = user_key_equivalent_of(receiver)
        .map(|(_, key)| key)
        .unwrap_or_default();
    objc::arc::autorelease(foundation::string::from_str(&key))
}

/// `-userKeyEquivalentModifierMask`, the modifiers of that shortcut.
unsafe extern "C" fn user_key_equivalent_modifier_mask(receiver: Id, _sel: Sel) -> usize {
    user_key_equivalent_of(receiver).map_or(0, |(mask, _)| mask)
}

/// The plain integer accessors, each reading or writing one field.
macro_rules! integer_accessors {
    ($($get:ident / $set:ident => $field:ident),* $(,)?) => {
        $(
            unsafe extern "C" fn $get(receiver: Id, _sel: Sel) -> isize {
                item_of(receiver).$field as isize
            }
            unsafe extern "C" fn $set(receiver: Id, _sel: Sel, value: isize) {
                item_of(receiver).$field = value as _;
            }
        )*
    };
}

integer_accessors! {
    item_tag / set_item_tag => tag,
    item_state / set_item_state => state,
}

unsafe extern "C" fn is_enabled(receiver: Id, _sel: Sel) -> u8 {
    (item_of(receiver).enabled != 0) as u8
}

unsafe extern "C" fn set_enabled(receiver: Id, _sel: Sel, enabled: u8) {
    item_of(receiver).enabled = enabled as usize;
}

unsafe extern "C" fn is_hidden(receiver: Id, _sel: Sel) -> u8 {
    (item_of(receiver).hidden != 0) as u8
}

unsafe extern "C" fn set_hidden(receiver: Id, _sel: Sel, hidden: u8) {
    item_of(receiver).hidden = hidden as usize;
}

unsafe extern "C" fn allows_key_equivalent_when_hidden(receiver: Id, _sel: Sel) -> u8 {
    (item_of(receiver).key_equivalent_when_hidden != 0) as u8
}

unsafe extern "C" fn set_allows_key_equivalent_when_hidden(receiver: Id, _sel: Sel, allows: u8) {
    item_of(receiver).key_equivalent_when_hidden = allows as usize;
}

unsafe extern "C" fn allows_automatic_key_equivalent_localization(receiver: Id, _sel: Sel) -> u8 {
    (item_of(receiver).no_key_equivalent_localization == 0) as u8
}

unsafe extern "C" fn set_allows_automatic_key_equivalent_localization(
    receiver: Id,
    _sel: Sel,
    allows: u8,
) {
    item_of(receiver).no_key_equivalent_localization = (allows == 0) as usize;
}

unsafe extern "C" fn allows_automatic_key_equivalent_mirroring(receiver: Id, _sel: Sel) -> u8 {
    (item_of(receiver).no_key_equivalent_mirroring == 0) as u8
}

unsafe extern "C" fn set_allows_automatic_key_equivalent_mirroring(
    receiver: Id,
    _sel: Sel,
    allows: u8,
) {
    item_of(receiver).no_key_equivalent_mirroring = (allows == 0) as usize;
}

/// The requests that describe how a menu *looks*, which nothing here draws.
/// `+[NSMenuItem separatorItem]`, the divider in a menu.
///
/// A fresh item each time, as Apple's is: a separator goes into exactly one menu
/// at one index, and a shared singleton put into two menus would be at one index
/// in both.
unsafe extern "C" fn separator_item(_class: Id, _sel: Sel) -> Id {
    let class = objc::class::lookup(c"NSMenuItem").expect("declared before its methods");
    let object = objc::object::create_instance(class, 0);
    item_of(object).separator = 1;
    objc::arc::autorelease(object)
}

/// `+[NSMenuItem sectionHeaderWithTitle:]`: a title over the items below it,
/// which cannot be chosen.
unsafe extern "C" fn section_header(class: Id, _sel: Sel, title: Id) -> Id {
    // SAFETY: a class object, and the prototypes of the methods sent.
    unsafe {
        let item = objc::msg_send!(class, objc::sel::get("alloc"); Id);
        let item = objc::msg_send!(item, objc::sel::get("init"); Id);
        objc::msg_send!(item, objc::sel::get("setTitle:"), title => Id; ());
        objc::msg_send!(item, objc::sel::get("setEnabled:"), 0u8 => u8; ());
        crate::props::set_integer_of(item, SECTION_HEADER, 1);
        objc::arc::autorelease(item)
    }
}

/// The property that marks an item [`section_header`] made.
const SECTION_HEADER: &str = "sectionHeader";

unsafe extern "C" fn is_section_header(receiver: Id, _sel: Sel) -> u8 {
    (crate::props::integer(receiver, SECTION_HEADER) != 0) as u8
}

unsafe extern "C" fn is_separator_item(receiver: Id, _sel: Sel) -> u8 {
    item_of(receiver).separator as u8
}

/// `-hasSubmenu`, which a caller asks before descending rather than reading
/// `-submenu` and testing it for nil.
unsafe extern "C" fn has_submenu(receiver: Id, _sel: Sel) -> u8 {
    !item_of(receiver).submenu.is_null() as u8
}

unsafe extern "C" fn key_equivalent_modifier_mask(receiver: Id, _sel: Sel) -> usize {
    item_of(receiver).modifier_mask
}

unsafe extern "C" fn set_key_equivalent_modifier_mask(receiver: Id, _sel: Sel, mask: usize) {
    item_of(receiver).modifier_mask = mask;
}

unsafe extern "C" fn item_tool_tip(receiver: Id, _sel: Sel) -> Id {
    item_of(receiver).tool_tip
}

unsafe extern "C" fn set_item_tool_tip(receiver: Id, _sel: Sel, text: Id) {
    let item = item_of(receiver);
    objc::arc::release(item.tool_tip);
    item.tool_tip = objc::arc::retain(text);
}

unsafe extern "C" fn item_image(receiver: Id, _sel: Sel) -> Id {
    item_of(receiver).image
}

unsafe extern "C" fn set_item_image(receiver: Id, _sel: Sel, image: Id) {
    let item = item_of(receiver);
    objc::arc::release(item.image);
    item.image = objc::arc::retain(image);
}

unsafe extern "C" fn item_view(receiver: Id, _sel: Sel) -> Id {
    item_of(receiver).view
}

unsafe extern "C" fn set_item_view(receiver: Id, _sel: Sel, view: Id) {
    let item = item_of(receiver);
    objc::arc::release(item.view);
    item.view = objc::arc::retain(view);
}

unsafe extern "C" fn autoenables_items(receiver: Id, _sel: Sel) -> u8 {
    (menu_of(receiver).no_autoenable == 0) as u8
}

unsafe extern "C" fn set_autoenables_items(receiver: Id, _sel: Sel, value: u8) {
    menu_of(receiver).no_autoenable = (value == 0) as usize;
}

/// `-cancelTracking`, and `-cancelTrackingWithoutAnimation`, as panels here
/// never animate.
unsafe extern "C" fn cancel_tracking(receiver: Id, _sel: Sel) {
    crate::decor::cancel_tracking(receiver);
}

/// `-[NSMenuItemBadge initWithString:]`.
unsafe extern "C" fn init_badge_with_string(receiver: Id, _sel: Sel, string: Id) -> Id {
    unsafe { props::set_copied(receiver, objc::sel::get("setStringValue:"), string) };
    receiver
}

/// Where `-allowsContextMenuPlugIns` is kept, inverted so that a fresh menu
/// allows them. Contextual menu plug-ins do not exist, so it is remembered only.
fn disallows_plug_ins() -> *const std::ffi::c_void {
    objc::sel::get("disallowsContextMenuPlugIns") as *const std::ffi::c_void
}

unsafe extern "C" fn allows_context_menu_plug_ins(receiver: Id, _sel: Sel) -> u8 {
    objc::arc::associated(receiver, disallows_plug_ins()).is_null() as u8
}

unsafe extern "C" fn set_allows_context_menu_plug_ins(receiver: Id, _sel: Sel, value: u8) {
    objc::arc::set_associated_word(receiver, disallows_plug_ins(), (value == 0) as usize);
}

/// Remembered only: the menu bar is chrome drawn by the compositor here, so
/// hiding it has no effect, but `+menuBarVisible` should read back what was set.
static MENU_BAR_VISIBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

unsafe extern "C" fn menu_bar_visible(_class: Id, _sel: Sel) -> u8 {
    MENU_BAR_VISIBLE.load(std::sync::atomic::Ordering::Relaxed) as u8
}

unsafe extern "C" fn set_menu_bar_visible(_class: Id, _sel: Sel, value: u8) {
    MENU_BAR_VISIBLE.store(value != 0, std::sync::atomic::Ordering::Relaxed);
}

unsafe extern "C" fn is_alternate(receiver: Id, _sel: Sel) -> u8 {
    item_of(receiver).alternate as u8
}

unsafe extern "C" fn set_alternate(receiver: Id, _sel: Sel, value: u8) {
    item_of(receiver).alternate = value as usize;
}

unsafe extern "C" fn indentation_level(receiver: Id, _sel: Sel) -> isize {
    item_of(receiver).indentation
}

unsafe extern "C" fn set_indentation_level(receiver: Id, _sel: Sel, value: isize) {
    item_of(receiver).indentation = value.clamp(0, 15);
}

/// `-[NSMenu update]`: validation happens as a menu opens, so there is
/// nothing to bring up to date ahead of that.
unsafe extern "C" fn update(_receiver: Id, _sel: Sel) {}

/// `-[NSMenu performKeyEquivalent:]`: find the item whose key equivalent the
/// event is, here or in a submenu, and choose it if it is enabled.
unsafe extern "C" fn perform_key_equivalent(receiver: Id, _sel: Sel, event: Id) -> u8 {
    // SAFETY: an event, which answers both; sent rather than read so a
    // guest's own `NSEvent` subclass answers for itself.
    let (characters, modifiers) = unsafe {
        let text: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc::msg::entry());
        let flags: unsafe extern "C" fn(Id, Sel) -> u64 = std::mem::transmute(objc::msg::entry());
        (
            text(event, objc::sel::get("charactersIgnoringModifiers")),
            flags(event, objc::sel::get("modifierFlags")),
        )
    };
    if characters.is_null() {
        return 0;
    }
    // SAFETY: an `NSString`.
    let characters =
        String::from_utf8_lossy(&unsafe { foundation::string::bytes(characters) }).into_owned();
    let item = match find_key_equivalent(receiver, event, &characters, modifiers, 0) {
        Some(Equivalent::Item(item)) => item,
        // A nil action is the delegate taking the key itself, as Qt does for a
        // shortcut the focused widget wants.
        Some(Equivalent::Delegated(menu, target, action)) => {
            send_action(action, target, menu);
            return 1;
        }
        None => return 0,
    };
    if !is_item_enabled(item) {
        return 0;
    }
    perform(item);
    1
}

/// `-performActionForItemAtIndex:`.
unsafe extern "C" fn perform_action_for_item_at_index(receiver: Id, _sel: Sel, index: isize) {
    let list = items_of(receiver);
    if let Some(at) = corefoundation::collections::at(index, list.values.len()) {
        perform(list.values[at] as Id);
    }
}

unsafe extern "C" fn ignored_object(_receiver: Id, _sel: Sel, _object: Id) {}

unsafe extern "C" fn set_represented_object(receiver: Id, _sel: Sel, object: Id) {
    let item = item_of(receiver);
    let old = std::mem::replace(&mut item.represented, objc::arc::retain(object));
    objc::arc::release(old);
}

unsafe extern "C" fn represented_object(receiver: Id, _sel: Sel) -> Id {
    item_of(receiver).represented
}

/// `-insertItemWithTitle:action:keyEquivalent:atIndex:`: a new item, owned by
/// the menu, which is what the caller gets back.
unsafe extern "C" fn insert_item_with_title(
    receiver: Id,
    _sel: Sel,
    title: Id,
    action: Sel,
    key: Id,
    index: isize,
) -> Id {
    let class = objc::class::lookup(c"NSMenuItem").expect("declared before its methods");
    let item = objc::object::create_instance(class, 0);
    // SAFETY: the item's own initialiser, and the menu's own insert.
    unsafe {
        let init: unsafe extern "C" fn(Id, Sel, Id, Sel, Id) -> Id =
            std::mem::transmute(objc::msg::entry());
        let item = init(
            item,
            objc::sel::get("initWithTitle:action:keyEquivalent:"),
            title,
            action,
            key,
        );
        insert_item(receiver, objc::sel::get("insertItem:atIndex:"), item, index);
        objc::arc::release(item);
        item
    }
}

/// `-addItemWithTitle:action:keyEquivalent:`, at the end.
unsafe extern "C" fn add_item_with_title(
    receiver: Id,
    sel: Sel,
    title: Id,
    action: Sel,
    key: Id,
) -> Id {
    // SAFETY: the same menu.
    let count = unsafe { number_of_items(receiver, objc::sel::get("numberOfItems")) };
    // SAFETY: as above.
    unsafe { insert_item_with_title(receiver, sel, title, action, key, count) }
}

unsafe extern "C" fn ignored_width(_receiver: Id, _sel: Sel, _width: f64) {}

unsafe extern "C" fn zero_width(_receiver: Id, _sel: Sel) -> f64 {
    0.0
}

/// The height reserved across the top of the screen for a global menu bar:
/// zero, because menus are shown in each window's chrome. A fullscreen
/// `-visibleFrame` subtracts it, so it must stay in step with `-menuBarHeight`.
pub(crate) fn global_menu_bar_height() -> f64 {
    0.0
}

/// `-menuBarHeight`: see [`global_menu_bar_height`].
unsafe extern "C" fn menu_bar_height(_receiver: Id, _sel: Sel) -> f64 {
    global_menu_bar_height()
}

/// Open `menu` modally at `point` in `window`'s base coordinates.
fn track_at(menu: Id, window: Id, point: NSPoint) -> bool {
    if menu.is_null() || window.is_null() {
        return false;
    }
    let y = crate::event::base_height(window) - point.y;
    crate::decor::track_modally(window, menu, point.x as f32, y as f32)
}

/// `+popUpContextMenu:withEvent:forView:`: at the event's location in the
/// view's window.
unsafe extern "C" fn pop_up_context_menu(_class: Id, _sel: Sel, menu: Id, event: Id, view: Id) {
    // SAFETY: a view of this crate's, or null.
    let window = match view.is_null() {
        true => std::ptr::null_mut(),
        false => unsafe { crate::view::window_of(view) },
    };
    // SAFETY: `-locationInWindow` is `NSPoint (id, SEL)` on an event.
    let point = unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> NSPoint =
            std::mem::transmute(objc::msg::entry_returning::<NSPoint>());
        f(event, objc::sel::get("locationInWindow"))
    };
    track_at(menu, window, point);
}

/// `-popUpMenuPositioningItem:atLocation:inView:`: the menu's top left at
/// `location` in `view`, or on the screen when there is no view.
///
/// FIXME (ACCURACY): the menu is not moved to put `item` at `location`.
unsafe extern "C" fn pop_up_positioning_item(
    receiver: Id,
    _sel: Sel,
    _item: Id,
    location: NSPoint,
    view: Id,
) -> u8 {
    let (window, point) = match view.is_null() {
        true => {
            let window = crate::window::key_window();
            if window.is_null() {
                return 0;
            }
            // SAFETY: `-convertPointFromScreen:` is `NSPoint (id, SEL, NSPoint)`.
            let point = unsafe {
                let f: unsafe extern "C" fn(Id, Sel, NSPoint) -> NSPoint =
                    std::mem::transmute(objc::msg::entry_returning::<NSPoint>());
                f(window, objc::sel::get("convertPointFromScreen:"), location)
            };
            (window, point)
        }
        // SAFETY: a view of this crate's, and `-convertPoint:toView:` is
        // `NSPoint (id, SEL, NSPoint, NSView *)`.
        false => unsafe {
            let f: unsafe extern "C" fn(Id, Sel, NSPoint, Id) -> NSPoint =
                std::mem::transmute(objc::msg::entry_returning::<NSPoint>());
            let point = f(
                view,
                objc::sel::get("convertPoint:toView:"),
                location,
                std::ptr::null_mut(),
            );
            (crate::view::window_of(view), point)
        },
    };
    u8::from(track_at(receiver, window, point))
}

/// `-[NSMenu copyWithZone:]`: a menu of copies of the items, which no item
/// has for its submenu yet.
unsafe extern "C" fn copy_menu(receiver: Id, _sel: Sel, zone: *mut c_void) -> Id {
    // SAFETY: a live menu.
    let Some(class) = (unsafe { objc::object::class_of(receiver) }) else {
        return ptr::null_mut();
    };
    let copy = objc::object::create_instance(class, 0);
    let (from, to) = (menu_of(receiver), menu_of(copy));
    to.title = objc::arc::retain(from.title);
    to.delegate = from.delegate;
    to.no_autoenable = from.no_autoenable;
    let direction = "userInterfaceLayoutDirection";
    let value = crate::props::integer(receiver, direction);
    crate::props::set_integer_of(copy, direction, value);
    for item in items_of(receiver).values.clone() {
        // SAFETY: an item, whose subclass may copy itself another way.
        unsafe {
            let item = objc::msg_send!(
                item as Id, objc::sel::get("copyWithZone:"), zone => *mut c_void; Id
            );
            add_item(copy, objc::sel::get("addItem:"), item);
            objc::arc::release(item);
        }
    }
    copy
}

/// `-[NSMenuItem copyWithZone:]`: the item in no menu, with its submenu copied.
unsafe extern "C" fn copy_item(receiver: Id, _sel: Sel, zone: *mut c_void) -> Id {
    // SAFETY: a live item.
    let Some(class) = (unsafe { objc::object::class_of(receiver) }) else {
        return ptr::null_mut();
    };
    let copy = objc::object::create_instance(class, 0);
    let from = item_of(receiver);
    *item_of(copy) = MenuItem {
        title: objc::arc::retain(from.title),
        submenu: ptr::null_mut(),
        key_equivalent: objc::arc::retain(from.key_equivalent),
        menu: ptr::null_mut(),
        tool_tip: objc::arc::retain(from.tool_tip),
        image: objc::arc::retain(from.image),
        view: objc::arc::retain(from.view),
        represented: objc::arc::retain(from.represented),
        ..*from
    };
    let attributed = crate::props::object(receiver, "attributedTitle");
    // SAFETY: the copy and its original, both live.
    unsafe {
        if !attributed.is_null() {
            crate::props::set_copied(copy, objc::sel::get("setAttributedTitle:"), attributed);
        }
        if !from.submenu.is_null() {
            let submenu = objc::msg_send!(
                from.submenu, objc::sel::get("copyWithZone:"), zone => *mut c_void; Id
            );
            set_item_submenu(copy, objc::sel::get("setSubmenu:"), submenu);
            objc::arc::release(submenu);
        }
    }
    copy
}

pub(crate) fn install() {
    let menu = objc::class::lookup(c"NSMenu").expect("declared before its methods");
    class_methods!(menu, {
        "popUpContextMenu:withEvent:forView:" => pop_up_context_menu, c"v40@0:8@16@24@32";
        "menuBarVisible" => menu_bar_visible, c"c16@0:8";
        "setMenuBarVisible:" => set_menu_bar_visible, c"v20@0:8c16";
    });
    methods!(menu, {
        "initWithTitle:" => init_with_title, c"@24@0:8@16";
        "popUpMenuPositioningItem:atLocation:inView:" => pop_up_positioning_item,
            c"c48@0:8@16{CGPoint=dd}24@40";
        "copyWithZone:" => copy_menu, c"@24@0:8^v16";
        "title" => menu_title, c"@16@0:8";
        "setTitle:" => set_menu_title, c"v24@0:8@16";
        "itemArray" => menu_items, c"@16@0:8";
        "setItemArray:" => set_menu_items, c"v24@0:8@16";
        "numberOfItems" => number_of_items, c"q16@0:8";
        "menuBarHeight" => menu_bar_height, c"d16@0:8";
        "itemAtIndex:" => item_at_index, c"@24@0:8q16";
        "addItem:" => add_item, c"v24@0:8@16";
        "insertItem:atIndex:" => insert_item, c"v32@0:8@16q24";
        "insertItemWithTitle:action:keyEquivalent:atIndex:" => insert_item_with_title, c"@48@0:8@16:24@32q40";
        "addItemWithTitle:action:keyEquivalent:" => add_item_with_title, c"@40@0:8@16:24@32";
        "removeItem:" => remove_item, c"v24@0:8@16";
        "removeItemAtIndex:" => remove_item_at_index, c"v24@0:8q16";
        "removeAllItems" => remove_all_items, c"v16@0:8";
        "indexOfItem:" => index_of_item, c"q24@0:8@16";
        "indexOfItemWithTag:" => index_of_item_with_tag, c"q24@0:8q16";
        "indexOfItemWithSubmenu:" => index_of_item_with_submenu, c"q24@0:8@16";
        "indexOfItemWithTarget:andAction:" => index_of_item_with_target, c"q32@0:8@16:24";
        "indexOfItemWithRepresentedObject:" => index_of_item_with_represented, c"q24@0:8@16";
        "itemWithTag:" => item_with_tag, c"@24@0:8q16";
        "itemWithTitle:" => item_with_title, c"@24@0:8@16";
        "indexOfItemWithTitle:" => index_of_item_with_title, c"q24@0:8@16";
        "delegate" => menu_delegate, c"@16@0:8";
        "setDelegate:" => set_menu_delegate, c"v24@0:8@16";
        "supermenu" => supermenu, c"@16@0:8";
        "autoenablesItems" => autoenables_items, c"c16@0:8";
        "setAutoenablesItems:" => set_autoenables_items, c"v20@0:8c16";
        // FIXME (ACCURACY): kept and read back; menus lay out left to right
        // whatever it says.
        "userInterfaceLayoutDirection" => crate::props::get_integer, c"q16@0:8";
        "setUserInterfaceLayoutDirection:" => crate::props::set_integer, c"v24@0:8q16";
        "cancelTracking" => cancel_tracking, c"v16@0:8";
        "cancelTrackingWithoutAnimation" => cancel_tracking, c"v16@0:8";
        "allowsContextMenuPlugIns" => allows_context_menu_plug_ins, c"c16@0:8";
        "setAllowsContextMenuPlugIns:" => set_allows_context_menu_plug_ins, c"v20@0:8c16";
        "setMinimumWidth:" => ignored_width, c"v24@0:8d16";
        "minimumWidth" => zero_width, c"d16@0:8";
        "update" => update, c"v16@0:8";
        "performKeyEquivalent:" => perform_key_equivalent, c"c24@0:8@16";
        "performActionForItemAtIndex:" => perform_action_for_item_at_index, c"v24@0:8q16";
        "setSubmenu:forItem:" => ignored_object, c"v32@0:8@16@24";
        "font" => menu_font, c"@16@0:8";
        "setFont:" => crate::props::set_retained, c"v24@0:8@16";
    });

    let item = objc::class::lookup(c"NSMenuItem").expect("declared before its methods");
    class_methods!(item, {
        "separatorItem" => separator_item, c"@16@0:8";
        "sectionHeaderWithTitle:" => section_header, c"@24@0:8@16";
        "usesUserKeyEquivalents" => uses_user_key_equivalents, c"c16@0:8";
        "setUsesUserKeyEquivalents:" => set_uses_user_key_equivalents, c"v20@0:8c16";
    });
    properties!(menu, {
        retained "appearance", "setAppearance:";
    });
    properties!(item, {
        retained "badge", "setBadge:";
        copied "identifier", "setIdentifier:";
    });
    let badge = objc::class::lookup(c"NSMenuItemBadge").expect("declared before its methods");
    methods!(badge, {
        "initWithString:" => init_badge_with_string, c"@24@0:8@16";
        "stringValue" => props::get_object, c"@16@0:8";
    });
    methods!(item, {
        "init" => init_plain_item, c"@16@0:8";
        "initWithTitle:action:keyEquivalent:" => init_item, c"@40@0:8@16:24@32";
        "isAlternate" => is_alternate, c"c16@0:8";
        "setAlternate:" => set_alternate, c"v20@0:8c16";
        "indentationLevel" => indentation_level, c"q16@0:8";
        "setIndentationLevel:" => set_indentation_level, c"v24@0:8q16";
        "title" => item_title, c"@16@0:8";
        "setTitle:" => set_item_title, c"v24@0:8@16";
        "action" => item_action, c":16@0:8";
        "setAction:" => set_item_action, c"v24@0:8:16";
        "target" => item_target, c"@16@0:8";
        "setTarget:" => set_item_target, c"v24@0:8@16";
        "submenu" => item_submenu, c"@16@0:8";
        "setSubmenu:" => set_item_submenu, c"v24@0:8@16";
        "menu" => item_menu, c"@16@0:8";
        "setMenu:" => set_item_menu, c"v24@0:8@16";
        "keyEquivalent" => key_equivalent, c"@16@0:8";
        "setKeyEquivalent:" => set_key_equivalent, c"v24@0:8@16";
        "tag" => item_tag, c"q16@0:8";
        "setTag:" => set_item_tag, c"v24@0:8q16";
        "state" => item_state, c"q16@0:8";
        "setState:" => set_item_state, c"v24@0:8q16";
        "isEnabled" => is_enabled, c"c16@0:8";
        "setEnabled:" => set_enabled, c"v20@0:8c16";
        "isHidden" => is_hidden, c"c16@0:8";
        "setHidden:" => set_hidden, c"v20@0:8c16";
        "allowsKeyEquivalentWhenHidden" => allows_key_equivalent_when_hidden, c"c16@0:8";
        "setAllowsKeyEquivalentWhenHidden:" => set_allows_key_equivalent_when_hidden, c"v20@0:8c16";
        "allowsAutomaticKeyEquivalentLocalization" => allows_automatic_key_equivalent_localization,
            c"c16@0:8";
        "setAllowsAutomaticKeyEquivalentLocalization:"
            => set_allows_automatic_key_equivalent_localization, c"v20@0:8c16";
        "allowsAutomaticKeyEquivalentMirroring" => allows_automatic_key_equivalent_mirroring,
            c"c16@0:8";
        "setAllowsAutomaticKeyEquivalentMirroring:"
            => set_allows_automatic_key_equivalent_mirroring, c"v20@0:8c16";
        "setKeyEquivalentModifierMask:" => set_key_equivalent_modifier_mask, c"v24@0:8Q16";
        "keyEquivalentModifierMask" => key_equivalent_modifier_mask, c"Q16@0:8";
        "userKeyEquivalent" => user_key_equivalent, c"@16@0:8";
        "userKeyEquivalentModifierMask" => user_key_equivalent_modifier_mask, c"Q16@0:8";
        "copyWithZone:" => copy_item, c"@24@0:8^v16";
        "isSeparatorItem" => is_separator_item, c"c16@0:8";
        "isSectionHeader" => is_section_header, c"c16@0:8";
        "hasSubmenu" => has_submenu, c"c16@0:8";
        "toolTip" => item_tool_tip, c"@16@0:8";
        "setToolTip:" => set_item_tool_tip, c"v24@0:8@16";
        "image" => item_image, c"@16@0:8";
        "setImage:" => set_item_image, c"v24@0:8@16";
        "view" => item_view, c"@16@0:8";
        "setView:" => set_item_view, c"v24@0:8@16";
        "setOnStateImage:" => ignored_object, c"v24@0:8@16";
        "setOffStateImage:" => ignored_object, c"v24@0:8@16";
        "setMixedStateImage:" => ignored_object, c"v24@0:8@16";
        "setRepresentedObject:" => set_represented_object, c"v24@0:8@16";
        "representedObject" => represented_object, c"@16@0:8";
        "attributedTitle" => crate::props::get_object, c"@16@0:8";
        "setAttributedTitle:" => set_attributed_title, c"v24@0:8@16";
    });
}

// What the chrome reads off a menu, and what choosing an item does.

/// `[NSApp mainMenu]`, or nil.
pub(crate) fn main_menu() -> Id {
    let app = crate::application::shared();
    if app.is_null() {
        return app;
    }
    // SAFETY: `-mainMenu` is `id (id, SEL)` on the application.
    unsafe { objc::msg_send!(app, objc::sel::get("mainMenu"); Id) }
}

fn is_menu_item(object: Id) -> bool {
    // SAFETY: null or an object this runtime allocated.
    unsafe { objc::object::class_of(object) }.is_some_and(|c| {
        objc::class::lookup(c"NSMenuItem").is_some_and(|k| c.chain().any(|x| std::ptr::eq(x, k)))
    })
}

fn is_menu(object: Id) -> bool {
    // SAFETY: null or an object this runtime allocated.
    unsafe { objc::object::class_of(object) }.is_some_and(|c| {
        objc::class::lookup(c"NSMenu").is_some_and(|k| c.chain().any(|x| std::ptr::eq(x, k)))
    })
}

/// A menu's items that are shown: neither hidden nor alternates.
pub(crate) fn shown_items(menu: Id) -> Vec<Id> {
    if !is_menu(menu) {
        return Vec::new();
    }
    items_of(menu)
        .values
        .iter()
        .map(|value| *value as Id)
        .filter(|item| is_menu_item(*item))
        .filter(|item| item_of(*item).hidden == 0 && item_of(*item).alternate == 0)
        .collect()
}

fn string_of(object: Id) -> String {
    match object.is_null() {
        true => String::new(),
        // SAFETY: an `NSString`.
        false => {
            String::from_utf8_lossy(&unsafe { foundation::string::bytes(object) }).into_owned()
        }
    }
}

/// The title an item shows: its own, or its submenu's when it has none.
pub(crate) fn display_title(item: Id) -> String {
    let own = string_of(item_of(item).title);
    match own.is_empty() && !item_of(item).submenu.is_null() {
        true => string_of(menu_of(item_of(item).submenu).title),
        false => own,
    }
}

pub(crate) fn submenu_of(item: Id) -> Id {
    item_of(item).submenu
}

pub(crate) fn is_separator(item: Id) -> bool {
    item_of(item).separator != 0
}

pub(crate) fn state_of(item: Id) -> isize {
    item_of(item).state
}

pub(crate) fn indentation(item: Id) -> isize {
    item_of(item).indentation
}

/// `-setSeparatorItem` has no setter of AppKit's; a nib says so with a flag.
pub(crate) fn mark_separator(item: Id) {
    item_of(item).separator = 1;
}

/// The item's key equivalent and its `NSEventModifierFlags`.
pub(crate) fn key_equivalent_of(item: Id) -> (String, u64) {
    let item = item_of(item);
    (string_of(item.key_equivalent), item.modifier_mask as u64)
}

/// The item's key equivalent as a Mac menu shows it.
pub(crate) fn shortcut_label(item: Id) -> String {
    let (key, mask) = key_equivalent_of(item);
    use crate::keymap::flags;
    chrome::menu::shortcut_label(
        &key,
        chrome::menu::Modifiers {
            command: mask & flags::COMMAND != 0,
            shift: mask & flags::SHIFT != 0,
            option: mask & flags::OPTION != 0,
            control: mask & flags::CONTROL != 0,
        },
    )
}

/// The object an item's action goes to: its target, or the first responder
/// in the application's chain that implements the action.
fn target_of(item: Id) -> Id {
    let item = item_of(item);
    if item.action.is_null() {
        return std::ptr::null_mut();
    }
    crate::responder::target_for_action(item.action, item.target)
}

/// Whether `object` implements `sel`.
fn implements(object: Id, sel: Sel) -> bool {
    // SAFETY: a live object this runtime allocated.
    unsafe { objc::object::class_of(object) }.is_some_and(|c| c.method(sel).is_some())
}

/// Whether choosing the item would do anything, as AppKit decides it: an
/// item in a menu that enables its items is enabled when something takes
/// its action and, if that asks to, agrees.
pub(crate) fn is_item_enabled(item: Id) -> bool {
    let body = item_of(item);
    let menu = body.menu;
    let automatic = is_menu(menu) && menu_of(menu).no_autoenable == 0;
    // A pop-up button answers for an item of its menu that has no action.
    if !automatic || (body.action.is_null() && crate::popup::owns_menu(menu)) {
        return body.enabled != 0;
    }
    if !body.submenu.is_null() {
        return true;
    }
    let target = target_of(item);
    if target.is_null() {
        return false;
    }
    for validator in ["validateMenuItem:", "validateUserInterfaceItem:"] {
        let sel = objc::sel::get(validator);
        if implements(target, sel) {
            // SAFETY: both validators are `BOOL (id, SEL, id)`.
            return unsafe {
                let f: unsafe extern "C" fn(Id, Sel, Id) -> u8 =
                    std::mem::transmute(objc::msg::entry());
                f(target, sel, item) != 0
            };
        }
    }
    true
}

/// Whether the item is enabled as it was last set, with no validation:
/// what a menu bar title shows, which is asked every frame.
pub(crate) fn is_enabled_flag(item: Id) -> bool {
    item_of(item).enabled != 0 || !item_of(item).submenu.is_null()
}

/// Send the menu's delegate `selector` with the menu, if it implements it.
fn tell_delegate(menu: Id, selector: &str) {
    if !is_menu(menu) {
        return;
    }
    let delegate = menu_of(menu).delegate;
    let sel = objc::sel::get(selector);
    if delegate.is_null() || !implements(delegate, sel) {
        return;
    }
    // SAFETY: each delegate message here is `void (id, SEL, NSMenu *)`.
    unsafe {
        objc::msg_send!(delegate, sel, menu => Id; ());
    }
}

/// The items of a menu about to open, after its delegate has had the chance
/// to rebuild them, each retained for the caller - see [`release_items`].
pub(crate) fn prepare(menu: Id) -> Vec<Id> {
    tell_delegate(menu, "menuNeedsUpdate:");
    // A program may set its menus after launching; AppKit adds to them too.
    add_full_screen_item();
    shown_items(menu)
        .into_iter()
        .map(objc::arc::retain)
        .collect()
}

pub(crate) fn release_items(items: Vec<Id>) {
    items.into_iter().for_each(objc::arc::release);
}

pub(crate) fn will_open(menu: Id) {
    tell_delegate(menu, "menuWillOpen:");
}

pub(crate) fn did_close(menu: Id) {
    tell_delegate(menu, "menuDidClose:");
}

/// Choose `item`: its action is sent to its target, bracketed by the two
/// notifications AppKit posts about it.
pub(crate) fn perform(item: Id) {
    let body = item_of(item);
    if body.action.is_null() {
        return;
    }
    let (menu, action, target) = (body.menu, body.action, body.target);
    foundation::notification::post(
        "NSMenuWillSendActionNotification",
        menu,
        std::ptr::null_mut(),
    );
    send_action(action, target, item);
    foundation::notification::post(
        "NSMenuDidSendActionNotification",
        menu,
        std::ptr::null_mut(),
    );
}

fn send_action(action: Sel, target: Id, sender: Id) {
    let app = crate::application::shared();
    if action.is_null() || app.is_null() {
        return;
    }
    // SAFETY: `-sendAction:to:from:` is `BOOL (id, SEL, SEL, id, id)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Sel, Id, Id) -> u8 =
            std::mem::transmute(objc::msg::entry());
        f(
            app,
            objc::sel::get("sendAction:to:from:"),
            action,
            target,
            sender,
        );
    }
}

// The item AppKit adds for full screen, which a program's own menus never
// carry: Apple puts it in on the program's behalf.

/// The menu the full-screen item last went into, so an item a program took
/// out is not put back each time a menu opens.
static FULL_SCREEN_MENU: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `id (id, SEL)`, for the handful of getters read here.
fn send_id(receiver: Id, selector: &str) -> Id {
    // SAFETY: every selector passed here is a getter of that shape.
    unsafe { objc::msg_send!(receiver, objc::sel::get(selector); Id) }
}

/// Whether any item under `menu` already sends `action`.
fn sends_action(menu: Id, action: Sel, depth: usize) -> bool {
    if depth > 16 || !is_menu(menu) {
        return false;
    }
    items_of(menu).values.iter().any(|value| {
        let item = *value as Id;
        is_menu_item(item)
            && (std::ptr::eq(item_of(item).action, action)
                || sends_action(item_of(item).submenu, action, depth + 1))
    })
}

/// A top-level menu titled View, which AppKit prefers to the Window menu.
fn view_menu(root: Id) -> Id {
    shown_items(root)
        .into_iter()
        .map(submenu_of)
        .find(|menu| is_menu(*menu) && string_of(menu_of(*menu).title) == "View")
        .unwrap_or(std::ptr::null_mut())
}

/// `NSFullScreenMenuItemEverywhere` set to NO is the user's way of keeping
/// AppKit's item out; unset means AppKit adds it.
fn full_screen_item_refused() -> bool {
    default_is_no("NSFullScreenMenuItemEverywhere")
}

/// Whether the user default `key` is set, and to NO.
pub(crate) fn default_is_no(key: &str) -> bool {
    let Some(class) = objc::class::lookup(c"NSUserDefaults") else {
        return false;
    };
    let defaults = send_id(objc::class::ptr(class) as Id, "standardUserDefaults");
    if defaults.is_null() {
        return false;
    }
    let key = foundation::string::from_str(key);
    // SAFETY: `-objectForKey:` is `id (id, SEL, id)` and `-boolForKey:` is
    // `BOOL (id, SEL, id)`.
    let (set, on) = unsafe {
        let object: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            std::mem::transmute(objc::msg::entry());
        let flag: unsafe extern "C" fn(Id, Sel, Id) -> u8 = std::mem::transmute(objc::msg::entry());
        (
            !object(defaults, objc::sel::get("objectForKey:"), key).is_null(),
            flag(defaults, objc::sel::get("boolForKey:"), key) != 0,
        )
    };
    objc::arc::release(key);
    set && !on
}

/// Put "Enter Full Screen" (Control-Command-F) where AppKit does: at the end
/// of the View menu, or after Minimize and Zoom in the Window menu when there
/// is no View menu. The window's `-validateMenuItem:` keeps the title in step
/// with the window.
pub(crate) fn add_full_screen_item() {
    let root = main_menu();
    let action = objc::sel::get("toggleFullScreen:");
    if !is_menu(root) || sends_action(root, action, 0) || full_screen_item_refused() {
        return;
    }
    let view = view_menu(root);
    let menu = match view.is_null() {
        true => send_id(crate::application::shared(), "windowsMenu"),
        false => view,
    };
    let order = std::sync::atomic::Ordering::Relaxed;
    if !is_menu(menu) || FULL_SCREEN_MENU.swap(menu as usize, order) == menu as usize {
        return;
    }
    let Some(class) = objc::class::lookup(c"NSMenuItem") else {
        return;
    };
    let item = objc::object::create_instance(class, 0);
    let (title, key) = (
        foundation::string::from_str("Enter Full Screen"),
        foundation::string::from_str("f"),
    );
    // SAFETY: each prototype is the one its selector declares.
    unsafe {
        init_item(
            item,
            objc::sel::get("initWithTitle:action:keyEquivalent:"),
            title,
            action,
            key,
        )
    };
    objc::arc::release(title);
    objc::arc::release(key);
    use crate::keymap::flags;
    item_of(item).modifier_mask = (flags::CONTROL | flags::COMMAND) as usize;
    let list = &items_of(menu).values;
    let at = match view.is_null() {
        // After the last of Minimize and Zoom, or first when neither is there.
        true => {
            let window_actions = [
                objc::sel::get("performMiniaturize:"),
                objc::sel::get("performZoom:"),
            ];
            list.iter()
                .rposition(|value| {
                    is_menu_item(*value as Id)
                        && window_actions.contains(&item_of(*value as Id).action)
                })
                .map_or(0, |at| at + 1)
        }
        // At the end of the View menu, set off from what the program put there.
        false => {
            if list.last().is_some_and(|last| !is_separator(*last as Id)) {
                let separator = send_id(objc::class::ptr(class) as Id, "separatorItem");
                // SAFETY: `-addItem:` is `void (id, SEL, id)`.
                unsafe { add_item(menu, objc::sel::get("addItem:"), separator) };
            }
            items_of(menu).values.len()
        }
    };
    // SAFETY: `-insertItem:atIndex:` is `void (id, SEL, id, NSInteger)`.
    unsafe {
        insert_item(
            menu,
            objc::sel::get("insertItem:atIndex:"),
            item,
            at as isize,
        )
    };
    objc::arc::release(item);
}

/// The modifiers a key equivalent is compared by.
const EQUIVALENT_MODIFIERS: u64 = crate::keymap::flags::SHIFT
    | crate::keymap::flags::CONTROL
    | crate::keymap::flags::OPTION
    | crate::keymap::flags::COMMAND;

/// Whether an item with key equivalent `key` and modifier mask `mask` is what
/// a key press of `characters` (ignoring modifiers) with `modifiers` held
/// means.
pub(crate) fn matches_key_equivalent(
    key: &str,
    mask: u64,
    characters: &str,
    modifiers: u64,
) -> bool {
    let mut chars = key.chars();
    let (Some(wanted), None) = (chars.next(), chars.next()) else {
        return false;
    };
    let mut required = mask & EQUIVALENT_MODIFIERS;
    // An upper-case equivalent is the shifted key.
    if wanted.is_alphabetic() && wanted.is_uppercase() {
        required |= crate::keymap::flags::SHIFT;
    }
    let mut pressed = characters.chars();
    let (Some(pressed), None) = (pressed.next(), pressed.next()) else {
        return false;
    };
    let same_key = wanted.to_lowercase().eq(pressed.to_lowercase())
        // Return and Enter are one key equivalent.
        || (matches!(wanted, '\r' | '\u{3}') && matches!(pressed, '\r' | '\u{3}'));
    same_key && modifiers & EQUIVALENT_MODIFIERS == required
}

enum Equivalent {
    Item(Id),
    /// The menu whose delegate named a target and action for the key.
    Delegated(Id, Id, Sel),
}

/// `-menuHasKeyEquivalent:forEvent:target:action:`, asked before the menu's
/// own items. NO leaves the search to the items; Qt relies on that.
fn delegated_key_equivalent(menu: Id, event: Id) -> Option<Equivalent> {
    let delegate = menu_of(menu).delegate;
    let sel = objc::sel::get("menuHasKeyEquivalent:forEvent:target:action:");
    if delegate.is_null() || !implements(delegate, sel) {
        return None;
    }
    let mut target: Id = std::ptr::null_mut();
    let mut action: Sel = std::ptr::null();
    // SAFETY: `BOOL (id, SEL, NSMenu *, NSEvent *, id *, SEL *)`.
    let has = unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id, *mut Sel) -> u8 =
            std::mem::transmute(objc::msg::entry());
        f(delegate, sel, menu, event, &raw mut target, &raw mut action)
    };
    (has != 0).then_some(Equivalent::Delegated(menu, target, action))
}

/// The first item, depth first, whose key equivalent is this key press.
fn find_key_equivalent(
    menu: Id,
    event: Id,
    characters: &str,
    modifiers: u64,
    depth: usize,
) -> Option<Equivalent> {
    if depth > 16 {
        return None;
    }
    if let Some(delegated) = delegated_key_equivalent(menu, event) {
        return Some(delegated);
    }
    for item in shown_items(menu) {
        let body = item_of(item);
        if !body.submenu.is_null() {
            if let Some(found) =
                find_key_equivalent(body.submenu, event, characters, modifiers, depth + 1)
            {
                return Some(found);
            }
            continue;
        }
        let key = string_of(body.key_equivalent);
        if matches_key_equivalent(&key, body.modifier_mask as u64, characters, modifiers) {
            return Some(Equivalent::Item(item));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(title: &str) -> Id {
        crate::bootstrap();
        let object =
            objc::object::create_instance(objc::class::lookup(c"NSMenu").expect("NSMenu"), 0);
        // SAFETY: `-initWithTitle:` is `id (id, SEL, id)`.
        unsafe {
            init_with_title(
                object,
                objc::sel::get("initWithTitle:"),
                foundation::string::from_str(title),
            )
        }
    }

    fn item(tag: isize) -> Id {
        crate::bootstrap();
        let object = objc::object::create_instance(
            objc::class::lookup(c"NSMenuItem").expect("NSMenuItem"),
            0,
        );
        // SAFETY: `-setTag:` is `void (id, SEL, NSInteger)`.
        unsafe { set_item_tag(object, objc::sel::get("setTag:"), tag) };
        object
    }

    #[test]
    fn an_item_a_menu_has_not_got_is_at_minus_one() {
        crate::bootstrap();
        let new = |class: &std::ffi::CStr| {
            objc::object::create_instance(objc::class::lookup(class).expect("declared"), 0)
        };
        let (menu, first, second) = (new(c"NSMenu"), new(c"NSMenuItem"), new(c"NSMenuItem"));
        item_of(second).tag = 7;
        let sel = objc::sel::get("indexOfItemWithTag:");
        // SAFETY: a menu and items made here.
        unsafe {
            add_item(menu, objc::sel::get("addItem:"), first);
            add_item(menu, objc::sel::get("addItem:"), second);
            assert_eq!(index_of_item_with_tag(menu, sel, 7), 1);
            assert_eq!(index_of_item_with_tag(menu, sel, 8), -1);
            let title = foundation::string::from_str("absent");
            assert_eq!(index_of_item_with_title(menu, sel, title), -1);
        }
    }

    #[test]
    fn the_item_array_outlives_the_items_leaving_the_menu() {
        crate::bootstrap();
        let new = |class: &std::ffi::CStr| {
            objc::object::create_instance(objc::class::lookup(class).expect("declared"), 0)
        };
        let menu = new(c"NSMenu");
        // SAFETY: a menu and items made here, sent methods they have.
        unsafe {
            for _ in 0..3 {
                add_item(menu, objc::sel::get("addItem:"), new(c"NSMenuItem"));
            }
            let items = menu_items(menu, objc::sel::get("itemArray"));
            remove_all_items(menu, objc::sel::get("removeAllItems"));
            assert_eq!(number_of_items(menu, objc::sel::get("numberOfItems")), 0);
            assert_eq!(crate::collection::elements(items).len(), 3);
        }
    }

    #[test]
    fn a_copied_menu_has_items_and_submenus_of_its_own() {
        crate::bootstrap();
        // SAFETY: menus and items made here, sent methods they have.
        unsafe {
            let new = |class: &std::ffi::CStr| {
                objc::object::create_instance(objc::class::lookup(class).expect("declared"), 0)
            };
            let (menu, item, submenu) = (new(c"NSMenu"), new(c"NSMenuItem"), new(c"NSMenu"));
            item_of(item).tag = 7;
            set_item_submenu(item, objc::sel::get("setSubmenu:"), submenu);
            add_item(menu, objc::sel::get("addItem:"), item);

            let copy = copy_menu(menu, objc::sel::get("copyWithZone:"), ptr::null_mut());
            let copied = item_at_index(copy, objc::sel::get("itemAtIndex:"), 0);
            assert_ne!(copied, item);
            assert_eq!(item_of(copied).tag, 7);
            assert_eq!(item_of(copied).menu, copy);
            assert_ne!(item_of(copied).submenu, submenu);
            assert_eq!(menu_of(item_of(copied).submenu).supermenu, copied);
            assert_eq!(menu_of(submenu).supermenu, item);
            assert_eq!(item_of(item).menu, menu);
        }
    }

    #[test]
    fn a_key_equivalent_is_its_key_and_exactly_its_modifiers() {
        use crate::keymap::flags::{CAPS_LOCK, COMMAND, CONTROL, OPTION, SHIFT};
        assert!(matches_key_equivalent("s", COMMAND, "s", COMMAND));
        assert!(!matches_key_equivalent("s", COMMAND, "s", COMMAND | SHIFT));
        assert!(!matches_key_equivalent("s", COMMAND, "s", CONTROL));
        assert!(!matches_key_equivalent("s", COMMAND, "d", COMMAND));
        // An upper-case equivalent is the shifted key.
        assert!(matches_key_equivalent("S", COMMAND, "s", COMMAND | SHIFT));
        assert!(matches_key_equivalent(
            "z",
            COMMAND | OPTION,
            "z",
            COMMAND | OPTION
        ));
        // Caps lock is not a modifier an equivalent is chosen by.
        assert!(matches_key_equivalent(
            "s",
            COMMAND,
            "s",
            COMMAND | CAPS_LOCK
        ));
        assert!(!matches_key_equivalent("", COMMAND, "s", COMMAND));
    }

    #[test]
    fn a_user_key_equivalent_splits_into_modifiers_and_key() {
        use crate::keymap::flags::{COMMAND, CONTROL, OPTION, SHIFT};
        let both = (COMMAND | OPTION) as usize;
        assert_eq!(parse_user_key_equivalent("@~s"), (both, "s"));
        assert_eq!(
            parse_user_key_equivalent("^$k"),
            ((CONTROL | SHIFT) as usize, "k")
        );
        assert_eq!(parse_user_key_equivalent("@@"), (COMMAND as usize, "@"));
        assert_eq!(parse_user_key_equivalent("x"), (0, "x"));
        assert_eq!(parse_user_key_equivalent(""), (0, ""));
    }

    #[test]
    fn an_item_without_a_user_shortcut_answers_an_empty_user_key_equivalent() {
        let item = item(0);
        // SAFETY: `-setTitle:` is `void (id, SEL, id)`; `-userKeyEquivalent` is
        // `id (id, SEL)`.
        let key = unsafe {
            let title = foundation::string::from_str("Rosemary Test Item With No Shortcut");
            set_item_title(item, objc::sel::get("setTitle:"), title);
            objc::arc::release(title);
            user_key_equivalent(item, objc::sel::get("userKeyEquivalent"))
        };
        assert!(!key.is_null());
        assert_eq!(string_of(key), "");
        objc::arc::release(item);
    }

    static SAVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static ALLOWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

    unsafe extern "C" fn save(_receiver: Id, _sel: Sel, _sender: Id) {
        SAVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    unsafe extern "C" fn validate(_receiver: Id, _sel: Sel, _item: Id) -> u8 {
        ALLOWED.load(std::sync::atomic::Ordering::SeqCst) as u8
    }

    /// Command-S reaches a Save item two menus down, is refused while the
    /// target says the item is disabled, and is not taken by another key.
    #[test]
    fn a_key_equivalent_chooses_its_item_when_the_target_agrees() {
        crate::bootstrap();
        let class = objc::class::ptr(objc::class::lookup(c"NSApplication").expect("NSApplication"));
        // SAFETY: `+sharedApplication` is `id (Class, SEL)`.
        unsafe {
            objc::msg_send!(class as Id, objc::sel::get("sharedApplication"); Id);
        }
        let target_class = objc::class::allocate_pair(
            objc::class::lookup(c"NSObject"),
            c"RosemaryTestMenuTarget",
            0,
        )
        .expect("a class of this name is not declared elsewhere");
        target_class.add_method(
            objc::sel::get("rosemaryTestSave:"),
            save as objc::class::Imp,
            c"v24@0:8@16",
        );
        target_class.add_method(
            objc::sel::get("validateMenuItem:"),
            validate as objc::class::Imp,
            c"c24@0:8@16",
        );
        objc::class::register_pair(target_class);
        let target = objc::object::create_instance(target_class, 0);

        let root = menu("Main");
        let file = menu("File");
        let holder = item(0);
        let save_item = item(1);
        // SAFETY: each prototype is the one its selector declares.
        unsafe {
            init_plain_item(save_item, objc::sel::get("init"));
            set_item_action(
                save_item,
                objc::sel::get("setAction:"),
                objc::sel::get("rosemaryTestSave:"),
            );
            set_item_target(save_item, objc::sel::get("setTarget:"), target);
            set_key_equivalent(
                save_item,
                objc::sel::get("setKeyEquivalent:"),
                foundation::string::from_str("s"),
            );
            set_item_submenu(holder, objc::sel::get("setSubmenu:"), file);
            add_item(root, objc::sel::get("addItem:"), holder);
            add_item(file, objc::sel::get("addItem:"), save_item);
        }
        let press = |characters: &str, modifiers: u64| {
            let event = crate::nsevent::make(crate::nsevent::Fields {
                kind: crate::nsevent::kind::KEY_DOWN,
                modifiers,
                characters: objc::arc::autorelease(foundation::string::from_str(characters)),
                ..crate::nsevent::Fields::default()
            });
            // SAFETY: `-performKeyEquivalent:` is `BOOL (id, SEL, NSEvent *)`.
            unsafe { perform_key_equivalent(root, objc::sel::get("performKeyEquivalent:"), event) }
        };
        let command = crate::keymap::flags::COMMAND;
        let before = SAVES.load(std::sync::atomic::Ordering::SeqCst);
        ALLOWED.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(press("s", command), 1);
        assert_eq!(SAVES.load(std::sync::atomic::Ordering::SeqCst), before + 1);
        assert_eq!(press("d", command), 0, "no item has Command-D");

        ALLOWED.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!is_item_enabled(save_item));
        assert_eq!(press("s", command), 0, "a disabled item is not chosen");
        assert_eq!(SAVES.load(std::sync::atomic::Ordering::SeqCst), before + 1);

        // A menu that does not enable its own items goes by the flag alone.
        // SAFETY: `-setAutoenablesItems:` is `void (id, SEL, BOOL)`.
        unsafe { set_autoenables_items(file, objc::sel::get("setAutoenablesItems:"), 0) };
        assert!(is_item_enabled(save_item));
        ALLOWED.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    static PASTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    unsafe extern "C" fn paste(_receiver: Id, _sel: Sel, _sender: Id) {
        PASTES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// As Qt answers for a shortcut the focused widget wants: taken, no action.
    unsafe extern "C" fn take_key(_: Id, _: Sel, _: Id, _: Id, _: *mut Id, _: *mut Sel) -> u8 {
        1
    }

    #[test]
    fn a_delegate_that_takes_a_key_equivalent_keeps_the_item_from_firing() {
        crate::bootstrap();
        let app = objc::class::ptr(objc::class::lookup(c"NSApplication").expect("NSApplication"));
        let class = objc::class::allocate_pair(
            objc::class::lookup(c"NSObject"),
            c"RosemaryTestKeyTaker",
            0,
        )
        .expect("a class of this name is not declared elsewhere");
        class.add_method(
            objc::sel::get("rosemaryTestPaste:"),
            paste as objc::class::Imp,
            c"v24@0:8@16",
        );
        class.add_method(
            objc::sel::get("menuHasKeyEquivalent:forEvent:target:action:"),
            take_key as objc::class::Imp,
            c"c48@0:8@16@24^@32^:40",
        );
        objc::class::register_pair(class);
        let taker = objc::object::create_instance(class, 0);
        let root = menu("Main");
        let paste_item = item(4);
        // SAFETY: each prototype is the one its selector declares.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc::msg::entry());
            f(app as Id, objc::sel::get("sharedApplication"));
            init_plain_item(paste_item, objc::sel::get("init"));
            set_item_action(
                paste_item,
                objc::sel::get("setAction:"),
                objc::sel::get("rosemaryTestPaste:"),
            );
            set_item_target(paste_item, objc::sel::get("setTarget:"), taker);
            set_key_equivalent(
                paste_item,
                objc::sel::get("setKeyEquivalent:"),
                foundation::string::from_str("v"),
            );
            add_item(root, objc::sel::get("addItem:"), paste_item);
        }
        let press = || {
            let event = crate::nsevent::make(crate::nsevent::Fields {
                kind: crate::nsevent::kind::KEY_DOWN,
                modifiers: crate::keymap::flags::COMMAND,
                characters: objc::arc::autorelease(foundation::string::from_str("v")),
                ..crate::nsevent::Fields::default()
            });
            // SAFETY: `-performKeyEquivalent:` is `BOOL (id, SEL, NSEvent *)`.
            unsafe { perform_key_equivalent(root, objc::sel::get("performKeyEquivalent:"), event) }
        };
        let order = std::sync::atomic::Ordering::SeqCst;
        assert_eq!(press(), 1);
        assert_eq!(PASTES.load(order), 1);

        // SAFETY: `-setDelegate:` is `void (id, SEL, id)`.
        unsafe { set_menu_delegate(root, objc::sel::get("setDelegate:"), taker) };
        assert_eq!(press(), 1);
        assert_eq!(PASTES.load(order), 1);
    }

    /// An item nothing can take the action of is disabled, as AppKit greys
    /// out a menu item with nowhere to send it.
    #[test]
    fn an_action_nothing_implements_disables_its_item() {
        let file = menu("Edit");
        let orphan = item(3);
        // SAFETY: each prototype is the one its selector declares.
        unsafe {
            init_plain_item(orphan, objc::sel::get("init"));
            set_item_action(
                orphan,
                objc::sel::get("setAction:"),
                objc::sel::get("rosemaryTestNobodyImplementsThis:"),
            );
            add_item(file, objc::sel::get("addItem:"), orphan);
        }
        assert!(!is_item_enabled(orphan));
        assert!(is_enabled_flag(orphan), "the flag itself is still set");
    }

    /// A separator answers `-isSeparatorItem` and an ordinary item does not,
    /// which is how a caller walking a menu tells a divider from something with a
    /// title to read.
    #[test]
    fn a_separator_says_so_and_an_ordinary_item_does_not() {
        crate::bootstrap();
        let class = objc::class::ptr(objc::class::lookup(c"NSMenuItem").expect("NSMenuItem")) as Id;
        // SAFETY: `+separatorItem` is `id (Class, SEL)`.
        let separator = unsafe { separator_item(class, objc::sel::get("separatorItem")) };
        let plain = item(1);
        // SAFETY: `-isSeparatorItem` is `BOOL (id, SEL)` on items of this crate's.
        unsafe {
            let sel = objc::sel::get("isSeparatorItem");
            assert_eq!(is_separator_item(separator, sel), 1);
            assert_eq!(is_separator_item(plain, sel), 0);
        }
        // And two separators are two items, so each can sit at its own index.
        let second = unsafe { separator_item(class, objc::sel::get("separatorItem")) };
        assert_ne!(separator, second);
    }

    /// `-hasSubmenu` and `-indexOfItemWithSubmenu:` are the pair a caller uses to
    /// find where a submenu was attached.
    #[test]
    fn a_submenu_is_found_by_the_item_holding_it() {
        let parent = menu("Parent");
        let child = menu("Child");
        let holder = item(7);
        let plain = item(8);
        // SAFETY: menus and items this test made.
        unsafe {
            assert_eq!(has_submenu(holder, objc::sel::get("hasSubmenu")), 0);
            set_item_submenu(holder, objc::sel::get("setSubmenu:"), child);
            assert_eq!(has_submenu(holder, objc::sel::get("hasSubmenu")), 1);
            add_item(parent, objc::sel::get("addItem:"), plain);
            add_item(parent, objc::sel::get("addItem:"), holder);
            assert_eq!(
                index_of_item_with_submenu(
                    parent,
                    objc::sel::get("indexOfItemWithSubmenu:"),
                    child
                ),
                1
            );
            // A submenu this menu does not hold is -1, not 0.
            assert_eq!(
                index_of_item_with_submenu(
                    parent,
                    objc::sel::get("indexOfItemWithSubmenu:"),
                    menu("Elsewhere")
                ),
                -1
            );
        }
    }

    /// A tag is found through a submenu, which is how a program reaches the item
    /// it wants from the main menu.
    #[test]
    fn an_item_is_found_by_tag_through_a_submenu() {
        let root = menu("Main");
        let file = menu("File");
        let holder = item(0);
        let wanted = item(42);

        // SAFETY: each prototype is the one its selector declares.
        unsafe {
            set_item_submenu(holder, objc::sel::get("setSubmenu:"), file);
            add_item(root, objc::sel::get("addItem:"), holder);
            add_item(file, objc::sel::get("addItem:"), wanted);

            assert_eq!(
                item_with_tag(root, objc::sel::get("itemWithTag:"), 42),
                wanted
            );
            assert!(item_with_tag(root, objc::sel::get("itemWithTag:"), 7).is_null());
            // And the submenu knows the menu it hangs from, not the item.
            assert_eq!(supermenu(file, objc::sel::get("supermenu")), root);
        }
    }

    /// Adding, indexing and removing agree with each other.
    #[test]
    fn a_menus_items_are_the_ones_added_to_it() {
        let menu = menu("Edit");
        let first = item(1);
        let second = item(2);
        // SAFETY: each prototype is the one its selector declares.
        unsafe {
            add_item(menu, objc::sel::get("addItem:"), first);
            insert_item(menu, objc::sel::get("insertItem:atIndex:"), second, 0);
            assert_eq!(number_of_items(menu, objc::sel::get("numberOfItems")), 2);
            assert_eq!(
                item_at_index(menu, objc::sel::get("itemAtIndex:"), 0),
                second
            );
            assert_eq!(
                index_of_item(menu, objc::sel::get("indexOfItem:"), first),
                1
            );

            remove_item(menu, objc::sel::get("removeItem:"), second);
            assert_eq!(number_of_items(menu, objc::sel::get("numberOfItems")), 1);
            assert_eq!(
                item_at_index(menu, objc::sel::get("itemAtIndex:"), 0),
                first
            );
            // An index outside the list is nil rather than a panic.
            assert!(item_at_index(menu, objc::sel::get("itemAtIndex:"), 9).is_null());
            // A removed item no longer names the menu it left.
            assert!(item_menu(second, objc::sel::get("menu")).is_null());
            remove_item_at_index(menu, objc::sel::get("removeItemAtIndex:"), 0);
            assert_eq!(number_of_items(menu, objc::sel::get("numberOfItems")), 0);
        }
    }

    fn titles(menu: Id) -> Vec<String> {
        shown_items(menu)
            .into_iter()
            .map(|item| match is_separator(item) {
                true => "-".to_owned(),
                false => display_title(item),
            })
            .collect()
    }

    fn titled(title: &str, action: &str) -> Id {
        let object = item(0);
        // SAFETY: each prototype is the one its selector declares.
        unsafe {
            init_plain_item(object, objc::sel::get("init"));
            set_item_title(
                object,
                objc::sel::get("setTitle:"),
                foundation::string::from_str(title),
            );
            set_item_action(object, objc::sel::get("setAction:"), objc::sel::get(action));
        }
        object
    }

    /// A menu bar of `menus`, installed as the application's, whose Windows
    /// menu is `windows`.
    fn install_menu_bar(menus: &[Id], windows: Id) {
        crate::bootstrap();
        let class = objc::class::ptr(objc::class::lookup(c"NSApplication").expect("NSApplication"));
        // SAFETY: each message is the shape its selector declares.
        unsafe {
            let get: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc::msg::entry());
            let set: unsafe extern "C" fn(Id, Sel, Id) = std::mem::transmute(objc::msg::entry());
            let app = get(class as Id, objc::sel::get("sharedApplication"));
            let root = menu("Main");
            for submenu in menus {
                let holder = item(0);
                set_item_submenu(holder, objc::sel::get("setSubmenu:"), *submenu);
                add_item(root, objc::sel::get("addItem:"), holder);
            }
            set(app, objc::sel::get("setMainMenu:"), root);
            set(app, objc::sel::get("setWindowsMenu:"), windows);
        }
    }

    /// With no View menu, AppKit's item goes after Minimize and Zoom in the
    /// Window menu, once however often it is asked for, with AppKit's key.
    /// Given a View menu, it goes at the end of that instead.
    #[test]
    fn full_screen_item_joins_the_window_menu_or_the_view_menu() {
        let window = menu("Window");
        // SAFETY: each prototype is the one its selector declares.
        unsafe {
            for (title, action) in [
                ("Minimize", "performMiniaturize:"),
                ("Zoom", "performZoom:"),
                ("Bring All to Front", "arrangeInFront:"),
            ] {
                add_item(window, objc::sel::get("addItem:"), titled(title, action));
            }
        }
        install_menu_bar(&[menu("Edit"), window], window);
        add_full_screen_item();
        add_full_screen_item();
        assert_eq!(
            titles(window),
            [
                "Minimize",
                "Zoom",
                "Enter Full Screen",
                "Bring All to Front"
            ]
        );
        let added = shown_items(window)[2];
        assert_eq!(shortcut_label(added), "\u{2303}\u{2318}F");

        let view = menu("View");
        let other = menu("Window");
        // SAFETY: `-addItem:` is `void (id, SEL, id)`.
        unsafe {
            add_item(
                view,
                objc::sel::get("addItem:"),
                titled("Show Sidebar", "toggleSidebar:"),
            )
        };
        install_menu_bar(&[view, other], other);
        add_full_screen_item();
        assert_eq!(titles(view), ["Show Sidebar", "-", "Enter Full Screen"]);
        assert!(titles(other).is_empty());
    }
}
