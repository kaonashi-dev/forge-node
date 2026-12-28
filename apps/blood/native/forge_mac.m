// What the toolkit's macOS shell does not hand to the app: right clicks, files dropped from
// Finder, the app's own menu items, and changes of the system's appearance settings.
//
// Main thread only. Right clicks go into the toolkit's own queue; the rest waits here as text
// lines until `forge_mac_take`.
#import <AppKit/AppKit.h>
#import <objc/runtime.h>

extern uint64_t blood_ui_post_event(uint64_t host, uint64_t kind, uint64_t mods, int64_t a, int64_t b);

enum { EV_DOWN = 4, EV_UP = 5, EV_WAKE = 200, BUTTON_RIGHT = 1u << 16 };

static uint64_t g_host;
static NSMutableArray<NSString *> *g_inbox;

static void tell(NSString *line) {
    [g_inbox addObject:line];
    (void)blood_ui_post_event(g_host, EV_WAKE, 0, 0, 0);
}

static NSPoint from_top_left(NSWindow *window, NSPoint at) {
    return NSMakePoint(at.x, window.contentView.bounds.size.height - at.y);
}

static uint32_t mods_of(NSEventModifierFlags flags) {
    return ((flags & NSEventModifierFlagCommand) ? 1u : 0u) | ((flags & NSEventModifierFlagShift) ? 2u : 0u)
        | ((flags & NSEventModifierFlagOption) ? 4u : 0u);
}

static void post_right(NSEvent *event, uint64_t kind) {
    NSPoint at = from_top_left(event.window, event.locationInWindow);
    (void)blood_ui_post_event(g_host, kind, BUTTON_RIGHT | mods_of(event.modifierFlags), lround(at.x * 16), lround(at.y * 16));
}

static NSEvent *watch_buttons(NSEvent *event) {
    if (!(event.window.styleMask & NSWindowStyleMaskResizable)) return event;
    switch (event.type) {
        case NSEventTypeRightMouseDown: post_right(event, EV_DOWN); return event;
        case NSEventTypeRightMouseUp: post_right(event, EV_UP); return event;
        // The Mac's other right click. The left press is swallowed so the row is not chosen too.
        case NSEventTypeLeftMouseDown:
            if (!(event.modifierFlags & NSEventModifierFlagControl)) return event;
            post_right(event, EV_DOWN);
            post_right(event, EV_UP);
            return nil;
        default: return event;
    }
}

static NSDragOperation drag_entered(id self, SEL _cmd, id<NSDraggingInfo> info) {
    (void)self; (void)_cmd;
    BOOL files = [info.draggingPasteboard canReadObjectForClasses:@[NSURL.class] options:@{NSPasteboardURLReadingFileURLsOnlyKey : @YES}];
    return files ? NSDragOperationCopy : NSDragOperationNone;
}

static BOOL drag_dropped(id self, SEL _cmd, id<NSDraggingInfo> info) {
    (void)self; (void)_cmd;
    NSArray<NSURL *> *urls = [info.draggingPasteboard readObjectsForClasses:@[NSURL.class] options:@{NSPasteboardURLReadingFileURLsOnlyKey : @YES}];
    if (urls.count == 0) return NO;
    NSPoint at = from_top_left(info.draggingDestinationWindow, info.draggingLocation);
    NSMutableString *line = [NSMutableString stringWithFormat:@"drop %ld %ld", lround(at.x), lround(at.y)];
    for (NSURL *url in urls) [line appendFormat:@"\n%s", url.fileSystemRepresentation];
    tell(line);
    return YES;
}

@interface ForgeMenuTarget : NSObject
@end
@implementation ForgeMenuTarget
- (void)pick:(NSMenuItem *)item { tell([@"menu " stringByAppendingString:item.representedObject]); }
- (void)systemChanged:(NSNotification *)note { (void)note; tell(@"system"); }
@end

static ForgeMenuTarget *g_target;

/// Hooks the window that is open. Later calls do nothing, and neither does a headless render.
uint32_t forge_mac_start(uint64_t host) {
    if (g_target) return 1;
    NSWindow *window = nil;
    for (NSWindow *each in NSApp.windows) if (each.styleMask & NSWindowStyleMaskResizable) window = each;
    if (!window || !window.delegate) return 0;
    g_host = host;
    g_inbox = [NSMutableArray array];
    // A held key repeats, as a terminal needs, instead of offering accents.
    [NSUserDefaults.standardUserDefaults registerDefaults:@{@"ApplePressAndHoldEnabled" : @NO}];
    g_target = [ForgeMenuTarget new];
    [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskRightMouseDown | NSEventMaskRightMouseUp | NSEventMaskLeftMouseDown
                                          handler:^NSEvent *(NSEvent *event) { return watch_buttons(event); }];
    // A window asks its delegate about drags; the toolkit's delegate has no answer of its own.
    Class delegate = object_getClass(window.delegate);
    class_addMethod(delegate, @selector(draggingEntered:), (IMP)drag_entered, "Q@:@");
    class_addMethod(delegate, @selector(performDragOperation:), (IMP)drag_dropped, "B@:@");
    [window registerForDraggedTypes:@[NSPasteboardTypeFileURL]];
    [NSDistributedNotificationCenter.defaultCenter addObserver:g_target selector:@selector(systemChanged:) name:@"AppleInterfaceThemeChangedNotification" object:nil];
    [NSWorkspace.sharedWorkspace.notificationCenter addObserver:g_target selector:@selector(systemChanged:) name:NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification object:nil];
    return 1;
}

/// The next thing that happened, as UTF-8: its length, 0 when there is none. One that does not fit
/// in `cap` stays queued, so the caller can ask again with more room.
uint64_t forge_mac_take(uint8_t *out, size_t cap) {
    NSString *line = g_inbox.firstObject;
    if (!line) return 0;
    NSData *bytes = [line dataUsingEncoding:NSUTF8StringEncoding];
    if (bytes.length <= cap) {
        memcpy(out, bytes.bytes, bytes.length);
        [g_inbox removeObjectAtIndex:0];
    }
    return bytes.length;
}

/// Bit 0: the system is dark. Bit 1: it asks for less motion.
uint32_t forge_mac_system(void) {
    NSString *style = [NSUserDefaults.standardUserDefaults stringForKey:@"AppleInterfaceStyle"];
    return ([style isEqualToString:@"Dark"] ? 1u : 0u) | (NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion ? 2u : 0u);
}

static NSMenu *submenu(NSString *title) {
    NSMenu *bar = NSApp.mainMenu;
    if ([title isEqualToString:@"App"]) return bar.itemArray.firstObject.submenu;
    for (NSMenuItem *each in bar.itemArray) if ([each.submenu.title isEqualToString:title]) return each.submenu;
    NSMenuItem *top = [NSMenuItem new];
    top.submenu = [[NSMenu alloc] initWithTitle:title];
    if ([title isEqualToString:@"File"]) [bar insertItem:top atIndex:1]; else [bar addItem:top];
    if ([title isEqualToString:@"Help"]) NSApp.helpMenu = top.submenu;
    return top.submenu;
}

/// A key's name as AppKit takes it; a name it does not know gives an item without a key.
static NSString *key_equivalent(NSString *name) {
    if (name.length < 2) return name;
    NSArray<NSString *> *names = @[@"enter", @"tab", @"escape", @"backspace", @"delete", @"insert", @"home", @"end", @"pageup", @"pagedown", @"left", @"right", @"up", @"down", @"space", @"plus", @"comma"];
    const unichar keys[] = {0x0D, 0x09, 0x1B, 0x08, NSDeleteFunctionKey, NSInsertFunctionKey, NSHomeFunctionKey, NSEndFunctionKey, NSPageUpFunctionKey, NSPageDownFunctionKey, NSLeftArrowFunctionKey, NSRightArrowFunctionKey, NSUpArrowFunctionKey, NSDownArrowFunctionKey, ' ', '+', ','};
    NSUInteger at = [names indexOfObject:name];
    unichar key = at == NSNotFound ? 0 : keys[at];
    if (key == 0 && [name hasPrefix:@"f"]) key = (unichar)(NSF1FunctionKey + [name substringFromIndex:1].integerValue - 1);
    return key == 0 ? @"" : [NSString stringWithCharacters:&key length:1];
}

/// Replaces the app's own items. Each line of `text` is `menu, title, key, mods, on, checked, tag`
/// between tabs; an empty title is a separator. `mods` are the toolkit's bits, 1 command, 2 shift, 4 option, 8 control.
void forge_mac_menus(const uint8_t *text, size_t len) {
    if (!g_target) return;
    for (NSMenuItem *top in NSApp.mainMenu.itemArray) {
        for (NSMenuItem *each in top.submenu.itemArray.copy) if (each.tag == 7070) [top.submenu removeItem:each];
    }
    NSString *spec = [[NSString alloc] initWithBytes:text length:len encoding:NSUTF8StringEncoding];
    NSInteger in_app = 0;
    for (NSString *line in [spec componentsSeparatedByString:@"\n"]) {
        NSArray<NSString *> *f = [line componentsSeparatedByString:@"\t"];
        if (f.count != 7) continue;
        NSMenuItem *item = [NSMenuItem separatorItem];
        if (f[1].length > 0) {
            BOOL on = [f[4] isEqualToString:@"1"];
            item = [[NSMenuItem alloc] initWithTitle:f[1] action:on ? @selector(pick:) : nil keyEquivalent:key_equivalent(f[2])];
            uint32_t mods = (uint32_t)f[3].integerValue;
            item.keyEquivalentModifierMask = ((mods & 1) ? NSEventModifierFlagCommand : 0) | ((mods & 2) ? NSEventModifierFlagShift : 0) | ((mods & 4) ? NSEventModifierFlagOption : 0) | ((mods & 8) ? NSEventModifierFlagControl : 0);
            item.target = g_target;
            item.state = [f[5] isEqualToString:@"1"] ? NSControlStateValueOn : NSControlStateValueOff;
            item.representedObject = f[6];
        }
        item.tag = 7070;
        NSMenu *menu = submenu(f[0]);
        if ([f[0] isEqualToString:@"App"]) [menu insertItem:item atIndex:in_app++]; else [menu addItem:item];
    }
}
