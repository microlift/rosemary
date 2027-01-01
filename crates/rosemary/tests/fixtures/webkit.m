// One behaviour of WebKit per mode, each of which exits 0 if it is as on macOS.
#import <AppKit/AppKit.h>
#import <WebKit/WebKit.h>
#include <stdio.h>
#include <string.h>
#pragma clang diagnostic ignored "-Wdeprecated-declarations"

#define CHECK(test) do { if (!(test)) { fprintf(stderr, "failed: %s\n", #test); exit(1); } } while (0)

static void waitUntil(BOOL (^done)(void)) {
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:30];
    while (!done()) {
        CHECK(deadline.timeIntervalSinceNow > 0);
        @autoreleasepool {
            NSEvent *event = [NSApp nextEventMatchingMask:NSEventMaskAny
                untilDate:[NSDate dateWithTimeIntervalSinceNow:0.01]
                inMode:NSDefaultRunLoopMode dequeue:YES];
            if (event) [NSApp sendEvent:event];
        }
    }
}

@interface Client : NSObject <WKNavigationDelegate, WKUIDelegate, WKURLSchemeHandler,
    WKScriptMessageHandler, WKScriptMessageHandlerWithReply, WebFrameLoadDelegate>
@property BOOL finished;
@property BOOL cancelled;
@property int changes;
@property (strong) id body;
@property (strong) WKWebView *sender;
@property (strong) WKWebView *popup;
@end

@implementation Client
- (void)webView:(WKWebView *)view didFinishNavigation:(WKNavigation *)navigation {
    CHECK(navigation);
    self.finished = YES;
}
- (void)webView:(WKWebView *)view didFailProvisionalNavigation:(WKNavigation *)navigation
    withError:(NSError *)error {
    fprintf(stderr, "load failed: %s\n", error.description.UTF8String);
    exit(1);
}
- (void)webView:(WKWebView *)view decidePolicyForNavigationAction:(WKNavigationAction *)action
    decisionHandler:(void (^)(WKNavigationActionPolicy))decide {
    BOOL cancel = [action.request.URL.host isEqualToString:@"blocked.test"];
    decide(cancel ? WKNavigationActionPolicyCancel : WKNavigationActionPolicyAllow);
    if (cancel) self.cancelled = YES;
}
- (void)webView:(WKWebView *)view runJavaScriptConfirmPanelWithMessage:(NSString *)message
    initiatedByFrame:(WKFrameInfo *)frame completionHandler:(void (^)(BOOL))answer {
    answer([message isEqualToString:@"sure?"] && frame.isMainFrame);
}
- (WKWebView *)webView:(WKWebView *)view
    createWebViewWithConfiguration:(WKWebViewConfiguration *)configuration
    forNavigationAction:(WKNavigationAction *)action windowFeatures:(WKWindowFeatures *)features {
    CHECK(!action.targetFrame);
    CHECK(features.width.intValue == 120);
    self.popup = [[WKWebView alloc] initWithFrame:NSMakeRect(0, 0, 120, 80)
        configuration:configuration];
    return self.popup;
}
- (void)webView:(WKWebView *)view startURLSchemeTask:(id<WKURLSchemeTask>)task {
    CHECK([task.request.URL.scheme isEqualToString:@"app"]);
    NSData *page = [@"<title>custom</title>" dataUsingEncoding:NSUTF8StringEncoding];
    [task didReceiveResponse:[[NSURLResponse alloc] initWithURL:task.request.URL
        MIMEType:@"text/html" expectedContentLength:page.length textEncodingName:@"utf-8"]];
    [task didReceiveData:page];
    [task didFinish];
}
- (void)webView:(WKWebView *)view stopURLSchemeTask:(id<WKURLSchemeTask>)task {}
- (void)userContentController:(WKUserContentController *)controller
    didReceiveScriptMessage:(WKScriptMessage *)message {
    CHECK([message.name isEqualToString:@"tell"]);
    self.body = message.body;
    self.sender = message.webView;
}
- (void)userContentController:(WKUserContentController *)controller
    didReceiveScriptMessage:(WKScriptMessage *)message
    replyHandler:(void (^)(id, NSString *))reply {
    reply(@{@"twice": @([message.body doubleValue] * 2)}, nil);
}
- (void)observeValueForKeyPath:(NSString *)path ofObject:(id)object
    change:(NSDictionary *)change context:(void *)context {
    self.changes++;
}
- (void)webView:(WebView *)view didFinishLoadForFrame:(WebFrame *)frame {
    CHECK(frame == view.mainFrame);
    self.finished = YES;
}
- (void)webView:(WebView *)view didClearWindowObject:(WebScriptObject *)window
    forFrame:(WebFrame *)frame {
    [window setValue:self forKey:@"client"];
}
- (NSString *)greet:(NSString *)name times:(int)times {
    return [NSString stringWithFormat:@"hi %@ %d", name, times];
}
+ (BOOL)isSelectorExcludedFromWebScript:(SEL)selector {
    return selector != @selector(greet:times:);
}
+ (NSString *)webScriptNameForSelector:(SEL)selector {
    return selector == @selector(greet:times:) ? @"greet" : nil;
}
@end

static Client *client;
static WKWebViewConfiguration *configuration;
static WKWebView *view;

static void load(NSString *html) {
    NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(100, 100, 400, 300)
        styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
    view = [[WKWebView alloc] initWithFrame:NSMakeRect(0, 0, 400, 200) configuration:configuration];
    view.navigationDelegate = client;
    view.UIDelegate = client;
    CHECK(view.navigationDelegate == (id)client);
    [window.contentView addSubview:view];
    [window orderFront:nil];
    CHECK([view loadHTMLString:html baseURL:[NSURL URLWithString:@"https://example.test/page"]]);
    waitUntil(^{ return client.finished; });
}

static id evaluate(NSString *script, NSError **error) {
    __block BOOL done = NO;
    __block id value;
    __block NSError *failure;
    [view evaluateJavaScript:script completionHandler:^(id result, NSError *reason) {
        value = result;
        failure = reason;
        done = YES;
    }];
    waitUntil(^{ return done; });
    if (error) *error = failure;
    return value;
}

static void navigation(void) {
    load(@"<title>Hello</title>");
    waitUntil(^{ return (BOOL)(view.title.length > 0); });
    CHECK([view.title isEqualToString:@"Hello"]);
    CHECK([view.URL.absoluteString isEqualToString:@"https://example.test/page"]);
    [view loadRequest:[NSURLRequest requestWithURL:[NSURL URLWithString:@"https://blocked.test/"]]];
    waitUntil(^{ return client.cancelled; });
}

static void script(void) {
    load(@"");
    NSArray *values = evaluate(@"[confirm('sure?'), innerWidth, innerHeight, null, '\u00e9', 2.5]", NULL);
    CHECK([values[0] boolValue]);
    CHECK([values[1] intValue] == 400 && [values[2] intValue] == 200);
    CHECK(values[3] == NSNull.null);
    CHECK([values[4] isEqualToString:@"\u00e9"]);
    CHECK([values[5] doubleValue] == 2.5);
    NSError *error;
    CHECK(!evaluate(@"missing.thing", &error));
    CHECK([error.domain isEqualToString:WKErrorDomain]);
    CHECK(error.code == WKErrorJavaScriptExceptionOccurred);
}

static void messages(void) {
    WKUserContentController *controller = configuration.userContentController;
    [controller addUserScript:[[WKUserScript alloc] initWithSource:@"window.injected = 7"
        injectionTime:WKUserScriptInjectionTimeAtDocumentStart forMainFrameOnly:YES]];
    [controller addScriptMessageHandler:client name:@"tell"];
    [controller addScriptMessageHandlerWithReply:client contentWorld:WKContentWorld.pageWorld
        name:@"ask"];
    load(@"<script>webkit.messageHandlers.tell.postMessage({injected: window.injected})</script>");
    waitUntil(^{ return (BOOL)(client.body != nil); });
    CHECK([client.body[@"injected"] intValue] == 7);
    CHECK(client.sender == view);
    __block double answer = 0;
    [view callAsyncJavaScript:@"return (await webkit.messageHandlers.ask.postMessage(x)).twice"
        arguments:@{@"x": @1.5} inFrame:nil inContentWorld:WKContentWorld.pageWorld
        completionHandler:^(id result, NSError *error) { answer = [result doubleValue]; }];
    waitUntil(^{ return (BOOL)(answer != 0); });
    CHECK(answer == 3);
}

static void scheme(void) {
    [configuration setURLSchemeHandler:client forURLScheme:@"app"];
    CHECK([configuration urlSchemeHandlerForURLScheme:@"app"] == (id)client);
    load(@"");
    client.finished = NO;
    [view loadRequest:[NSURLRequest requestWithURL:[NSURL URLWithString:@"app://host/page"]]];
    waitUntil(^{ return client.finished; });
    CHECK([evaluate(@"document.title", NULL) isEqualToString:@"custom"]);
}

static void popup(void) {
    configuration.preferences.javaScriptCanOpenWindowsAutomatically = YES;
    load(@"");
    evaluate(@"window.open('about:blank', 'x', 'width=120,height=80'); 1", NULL);
    CHECK(client.popup);
}

static void cookies(void) {
    WKHTTPCookieStore *store = configuration.websiteDataStore.httpCookieStore;
    NSHTTPCookie *cookie = [NSHTTPCookie cookieWithProperties:@{
        NSHTTPCookieName: @"k", NSHTTPCookieValue: @"v",
        NSHTTPCookieDomain: @"example.test", NSHTTPCookiePath: @"/"}];
    __block NSArray<NSHTTPCookie *> *kept;
    [store setCookie:cookie completionHandler:^{
        [store getAllCookies:^(NSArray<NSHTTPCookie *> *all) { kept = all; }];
    }];
    // A view starts the event loop that the store's answers arrive on.
    load(@"");
    waitUntil(^{ return (BOOL)(kept != nil); });
    CHECK(kept.count == 1);
    CHECK([kept[0].name isEqualToString:@"k"] && [kept[0].value isEqualToString:@"v"]);
}

// What a program that logs in by itself does to log its pages in.
static void session(void) {
    NSDictionary *header = @{@"Set-Cookie":
        @"login=secret; Domain=example.test; Path=/; HttpOnly; SameSite=Lax; Max-Age=600"};
    NSURL *url = [NSURL URLWithString:@"https://auth.example.test/"];
    NSMutableArray *cookies = [[NSHTTPCookie cookiesWithResponseHeaderFields:header
        forURL:url] mutableCopy];
    for (NSString *domain in @[@".example.test", @"example.test"])
        [cookies addObject:[NSHTTPCookie cookieWithProperties:@{
            NSHTTPCookieName: domain, NSHTTPCookieValue: @"v",
            NSHTTPCookieDomain: domain, NSHTTPCookiePath: @"/"}]];
    WKHTTPCookieStore *store = configuration.websiteDataStore.httpCookieStore;
    __block NSUInteger stored = 0;
    load(@"");
    for (NSHTTPCookie *cookie in cookies)
        [store setCookie:cookie completionHandler:^{ stored++; }];
    waitUntil(^{ return (BOOL)(stored == 3); });
    client.finished = NO;
    [view loadHTMLString:@"" baseURL:[NSURL URLWithString:@"https://www.example.test/"]];
    waitUntil(^{ return client.finished; });
    // The login reaches the subdomain, but not its scripts.
    CHECK([evaluate(@"document.cookie", NULL) isEqualToString:@".example.test=v"]);
    __block NSHTTPCookie *login;
    [store getAllCookies:^(NSArray<NSHTTPCookie *> *all) {
        for (NSHTTPCookie *cookie in all)
            if ([cookie.name isEqualToString:@"login"]) login = cookie;
    }];
    waitUntil(^{ return (BOOL)(login != nil); });
    CHECK([login.properties[NSHTTPCookieDomain] isEqualToString:@".example.test"]);
    CHECK(login.isHTTPOnly);
    CHECK([login.sameSitePolicy isEqualToString:NSHTTPCookieSameSiteLax]);
}

static void observation(void) {
    load(@"");
    client.finished = NO;
    [view addObserver:client forKeyPath:@"title" options:0 context:NULL];
    [view loadHTMLString:@"<title>Observed</title>" baseURL:nil];
    waitUntil(^{ return (BOOL)(client.changes > 0 && [view.title isEqualToString:@"Observed"]); });
    [view removeObserver:client forKeyPath:@"title"];
}

static void settings(void) {
    [configuration.preferences setValue:@YES forKey:@"developerExtrasEnabled"];
    CHECK([[configuration.preferences valueForKey:@"developerExtrasEnabled"] boolValue]);
    WKWebViewConfiguration *copy = [configuration copy];
    CHECK(copy != configuration);
    CHECK(copy.websiteDataStore == configuration.websiteDataStore);
    WKSnapshotConfiguration *snapshot = [WKSnapshotConfiguration new];
    snapshot.rect = CGRectMake(1, 2, 30, 40);
    CHECK(CGRectEqualToRect(snapshot.rect, CGRectMake(1, 2, 30, 40)));
    load(@"");
    [view setValue:@NO forKey:@"drawsBackground"];
    CHECK(![[view valueForKey:@"drawsBackground"] boolValue]);
}

static void legacy(void) {
    WebView *old = [[WebView alloc] initWithFrame:NSMakeRect(0, 0, 400, 200)
        frameName:nil groupName:nil];
    old.frameLoadDelegate = client;
    [old.mainFrame loadHTMLString:@"<title>old</title>" baseURL:nil];
    waitUntil(^{ return client.finished; });
    NSString *title = [old stringByEvaluatingJavaScriptFromString:@"document.title"];
    CHECK([title isEqualToString:@"old"]);
    NSString *greeting = [old stringByEvaluatingJavaScriptFromString:@"client.greet('you', 3)"];
    CHECK([greeting isEqualToString:@"hi you 3"]);
    id object = [old.windowScriptObject evaluateWebScript:@"({k: 5})"];
    CHECK([[object valueForKey:@"k"] intValue] == 5);
    [old close];
}

int main(int argc, char **argv) {
    CHECK(argc == 2);
    static const struct { const char *name; void (*run)(void); } MODES[] = {
        {"navigation", navigation}, {"script", script}, {"messages", messages},
        {"scheme", scheme}, {"popup", popup}, {"cookies", cookies}, {"session", session},
        {"observation", observation}, {"settings", settings}, {"legacy", legacy},
    };
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        client = [Client new];
        configuration = [WKWebViewConfiguration new];
        configuration.websiteDataStore = [WKWebsiteDataStore nonPersistentDataStore];
        for (size_t i = 0; i < sizeof(MODES) / sizeof(*MODES); i++) {
            if (strcmp(MODES[i].name, argv[1]) == 0) {
                MODES[i].run();
                puts("ok");
                exit(0);
            }
        }
    }
    return 2;
}
