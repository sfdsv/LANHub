#import <AppKit/AppKit.h>

typedef void (*Action)(const char *);
typedef void (*Poll)(void);
@interface HubMenu : NSObject <NSApplicationDelegate>
@property NSStatusItem *item;
@property NSMenuItem *status, *clipboard, *startup, *stopInput, *reconnect;
@property Action action;
@property Poll poll;
@end

@implementation HubMenu
- (void)choose:(NSMenuItem *)sender { self.action([sender.representedObject UTF8String]); }
- (NSMenuItem *)add:(NSString *)title command:(NSString *)command {
    NSMenuItem *entry = [self.item.menu addItemWithTitle:title action:@selector(choose:) keyEquivalent:@""];
    entry.target = self;
    entry.representedObject = command;
    return entry;
}
- (void)applicationDidFinishLaunching:(NSNotification *)note {
    NSApp.servicesProvider = self;
    self.item = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
    self.item.menu = [[NSMenu alloc] initWithTitle:@"LANHub"];
    self.item.button.image = [NSImage imageWithSystemSymbolName:@"network" accessibilityDescription:@"LANHub"];
    [self add:@"打开 LANHub" command:@"open"];
    [self.item.menu addItem:NSMenuItem.separatorItem];
    self.status = [self.item.menu addItemWithTitle:@"LANHub" action:nil keyEquivalent:@""];
    self.clipboard = [self add:@"启用剪贴板同步" command:@"toggle"];
    self.reconnect = [self add:@"重新连接剪贴板" command:@"reconnect"];
    self.stopInput = [self add:@"关闭键鼠共享" command:@"inputStop"];
    [self.item.menu addItem:NSMenuItem.separatorItem];
    [self add:@"发送文件…" command:@"pick-files"];
    [self add:@"发送文件夹…" command:@"pick-folder"];
    [self add:@"打开接收目录" command:@"inbox"];
    [self add:@"传输任务" command:@"tasks"];
    [self.item.menu addItem:NSMenuItem.separatorItem];
    self.startup = [self add:@"登录时启动" command:@"toggle-auto"];
    [self.item.menu addItem:NSMenuItem.separatorItem];
    [self add:@"退出 LANHub" command:@"quit"];
    self.poll();
    [NSTimer scheduledTimerWithTimeInterval:0.4 repeats:YES block:^(NSTimer *t){self.poll();}];
}
// Launch Services supplies the selection. Display the destination and ask
// before forwarding any paths. The worker revalidates both grants.
- (void)sendFiles:(NSPasteboard *)board userData:(NSString *)userData error:(NSString **)error {
    NSArray<NSURL *> *urls = [board readObjectsForClasses:@[NSURL.class]
        options:@{NSPasteboardURLReadingFileURLsOnlyKey:@YES}];
    if (urls.count == 0) { if (error) *error=@"请在访达中选择文件"; return; }
    NSData *bytes = [NSData dataWithContentsOfFile:@"devices.json"];
    id config = bytes && bytes.length <= 16777216 ? [NSJSONSerialization JSONObjectWithData:bytes options:0 error:NULL] : nil;
    id rows = [config isKindOfClass:NSDictionary.class] ? config[@"devices"] : nil;
    NSPopUpButton *choices = [[NSPopUpButton alloc] initWithFrame:NSMakeRect(0,0,340,28)];
    if ([rows isKindOfClass:NSArray.class]) for (id d in rows) {
        if (![d isKindOfClass:NSDictionary.class] || ![d[@"menu"] isEqual:@YES] || ![d[@"send"] isEqual:@YES] ||
            ![d[@"id"] isKindOfClass:NSString.class] || ![d[@"name"] isKindOfClass:NSString.class]) continue;
        NSString *label = [NSString stringWithFormat:@"%@ · %@ · %@",d[@"name"],d[@"host"],d[@"id"]];
        [choices addItemWithTitle:label];
        choices.lastItem.representedObject = d[@"id"];
    }
    if (!choices.numberOfItems) {
        if (error) *error = @"请先在 LANHub 中为目标设备启用发送和右键发送";
        self.action("settings");
        return;
    }
    NSAlert *alert = [NSAlert new];
    alert.messageText = [NSString stringWithFormat:@"发送 %lu 项到所选设备？",(unsigned long)urls.count];
    alert.informativeText = urls.firstObject.path;
    alert.accessoryView = choices;
    [alert addButtonWithTitle:@"发送"];
    [alert addButtonWithTitle:@"取消"];
    [NSApp activate];
    if (alert.runModal != NSAlertFirstButtonReturn) return;
    NSMutableArray *args = [NSMutableArray arrayWithObjects:@"send-id",choices.selectedItem.representedObject,nil];
    for (NSURL *url in urls) {
        if (!url.fileURL || !url.path.isAbsolutePath) { if (error) *error=@"路径无效"; return; }
        [args addObject:url.path];
    }
    NSTask *task = [NSTask new];
    task.executableURL = NSBundle.mainBundle.executableURL;
    task.arguments = args;
    NSError *failure = nil;
    if (![task launchAndReturnError:&failure] && error) *error=failure.localizedDescription;
}
- (BOOL)applicationShouldHandleReopen:(NSApplication *)app hasVisibleWindows:(BOOL)visible {
    self.action("open");
    return YES;
}
@end

static HubMenu *hub;
void hub_update(const char *title, const char *state, bool enabled, bool login, bool quit, const char *notice) {
    static NSDate *until;
    // NSStatusItem redraws a menu bar snapshot even on identical title writes.
    // Preserve a temporary notice while still updating the underlying controls.
    NSString *label = hub.status.title;
    if (*notice) {
        until = [NSDate dateWithTimeIntervalSinceNow:12];
        label = [NSString stringWithUTF8String:notice];
    } else if (!until || until.timeIntervalSinceNow <= 0) {
        until = nil;
        label = [NSString stringWithUTF8String:title];
    }
    if (![hub.status.title isEqualToString:label]) hub.status.title = label;
    if (![hub.item.button.toolTip isEqualToString:label]) hub.item.button.toolTip = label;
    NSString *badge = strcmp(state,"busy")==0 ? @" ↕" : @"";
    if (![hub.item.button.title isEqualToString:badge]) hub.item.button.title = badge;
    NSControlStateValue clip = enabled ? NSControlStateValueOn : NSControlStateValueOff;
    NSControlStateValue start = login ? NSControlStateValueOn : NSControlStateValueOff;
    BOOL hideStop = ![NSFileManager.defaultManager fileExistsAtPath:@"input-share.json"];
    if (hub.clipboard.state != clip) hub.clipboard.state = clip;
    if (hub.reconnect.hidden != !enabled) hub.reconnect.hidden = !enabled;
    if (hub.stopInput.hidden != hideStop) hub.stopInput.hidden = hideStop;
    if (hub.startup.state != start) hub.startup.state = start;
    if (quit) {
        [NSApp stop:nil];
        // A timer is not an NSEvent. Wake nextEvent so run returns immediately.
        [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined
            location:NSZeroPoint modifierFlags:0 timestamp:0 windowNumber:0 context:nil
            subtype:0 data1:0 data2:0] atStart:NO];
    }
}
void hub_run(Action action, Poll poll) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        hub = [HubMenu new];
        hub.action = action;
        hub.poll = poll;
        NSApp.delegate = hub;
        [NSApp run];
    }
}
