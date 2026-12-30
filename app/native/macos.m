#include "bridge.h"
#include "tray_icons.h"
#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#import <ServiceManagement/ServiceManagement.h>
#import <UserNotifications/UserNotifications.h>
#include <signal.h>
#include <stdlib.h>

static void emit(NSString *kind, NSString *value) {
    runberth_app_event(kind.UTF8String, (value ?: @"").UTF8String);
}

// Sparkle checks for, downloads, and installs updates. Only the Xcode build
// links it; a plain cargo build runs without it and keeps Rust's release
// check, so Sparkle is found at run time and used through these declarations.
@interface NSObject (RunberthSparkle)
- (instancetype)initWithStartingUpdater:(BOOL)startUpdater
                        updaterDelegate:(id)updaterDelegate
                     userDriverDelegate:(id)userDriverDelegate;
- (void)checkForUpdates:(id)sender;
@end

@interface Tray : NSObject <NSApplicationDelegate, NSMenuDelegate, UNUserNotificationCenterDelegate>
@property NSStatusItem *status;
@property NSString *menuJSON;
@property dispatch_source_t terminateSignal;
@property dispatch_source_t interruptSignal;
/* SPUStandardUpdaterController when Sparkle is present, otherwise nil. */
@property id updaterController;
/* An update Sparkle has ready, waiting to install and relaunch until the
 * change to the server under way ends. */
@property(copy) void (^postponedUpdate)(void);
/* The icon state from Rust, and the spinner's turn while jobs run. */
@property NSString *iconState;
@property CGFloat spin;
@property NSTimer *spinTimer;
/* Notifications need an app bundle; a bare cargo build has none. */
@property BOOL canNotify;
@end

@class Settings;
static Settings *settings;

static Tray *tray;

static NSImage *layer(const unsigned char *png, size_t length) {
    NSImage *image = [[NSImage alloc] initWithData:[NSData dataWithBytes:png length:length]];
    image.size = NSMakeSize(20, 20);
    return image;
}

/* The berth and boat in the menu bar's text colour, with a coloured badge in
 * the berth's entrance: a grey cross when the server is unreachable, a green
 * check when the latest runs passed, a red "!" when one failed, an amber
 * warning triangle when job results need a working GitHub token, and an orange
 * spinner, turned `angle` degrees, while jobs run. "idle" has no badge. */
static NSImage *trayIcon(NSString *state, CGFloat angle) {
    static NSImage *glyph, *cut, *cutAttention, *success, *failed, *offline, *attention, *running;
    if (!glyph) {
        glyph = layer(tray_glyph, sizeof tray_glyph);
        cut = layer(tray_glyph_cut, sizeof tray_glyph_cut);
        success = layer(tray_success, sizeof tray_success);
        failed = layer(tray_failed, sizeof tray_failed);
        offline = layer(tray_offline, sizeof tray_offline);
        cutAttention = layer(tray_glyph_cut_attention, sizeof tray_glyph_cut_attention);
        attention = layer(tray_attention, sizeof tray_attention);
        running = layer(tray_running, sizeof tray_running);
    }
    NSDictionary *badges = @{
        @"success" : success,
        @"failed" : failed,
        @"offline" : offline,
        @"attention" : attention,
        @"running" : running
    };
    NSImage *badge = badges[state];
    // The triangle needs its own cut-out; the round badges share one.
    NSImage *shape = !badge ? glyph : [state isEqualToString:@"attention"] ? cutAttention : cut;
    // Not a template, so the badge keeps its colour: the handler tints the
    // glyph for the appearance it is drawn in, light or dark menu bar.
    NSImage *icon = [NSImage imageWithSize:NSMakeSize(20, 20)
                                   flipped:NO
                            drawingHandler:^BOOL(NSRect rect) {
                              CGContextRef context = NSGraphicsContext.currentContext.CGContext;
                              CGContextBeginTransparencyLayer(context, NULL);
                              [shape drawInRect:rect];
                              [NSColor.labelColor set];
                              NSRectFillUsingOperation(rect, NSCompositingOperationSourceIn);
                              CGContextEndTransparencyLayer(context);
                              if (!badge)
                                  return YES;
                              if (angle != 0) {
                                  // The badge's centre on the 24-unit grid, (4.9, 4.9), at 20
                                  // points: x 4.9 * 20/24, y (24 - 4.9) * 20/24 from the bottom.
                                  NSAffineTransform *turn = [NSAffineTransform transform];
                                  [turn translateXBy:4.083 yBy:15.917];
                                  [turn rotateByDegrees:-angle];
                                  [turn translateXBy:-4.083 yBy:-15.917];
                                  [turn concat];
                              }
                              [badge drawInRect:rect];
                              return YES;
                            }];
    icon.cacheMode = NSImageCacheNever;
    icon.accessibilityDescription = @"Runberth";
    return icon;
}


/* ---- Settings window ---------------------------------------------------- */

static NSButton *pushButton(NSString *title, id target, SEL action) {
    NSButton *button = [NSButton buttonWithTitle:title target:target action:action];
    button.bezelStyle = NSBezelStyleRounded;
    return button;
}

/* Secondary text in a fixed-width column, so changing it wraps the text
 * instead of resizing the window. */
static NSTextField *noteLabel(void) {
    NSTextField *label = [NSTextField wrappingLabelWithString:@""];
    label.font = [NSFont systemFontOfSize:NSFont.smallSystemFontSize];
    label.textColor = NSColor.secondaryLabelColor;
    label.preferredMaxLayoutWidth = 300;
    [label.widthAnchor constraintEqualToConstant:300].active = YES;
    return label;
}

static NSTextField *textField(NSString *placeholder, CGFloat width, id delegate) {
    NSTextField *field = [NSTextField textFieldWithString:@""];
    field.placeholderString = placeholder;
    field.delegate = delegate;
    [field.widthAnchor constraintEqualToConstant:width].active = YES;
    return field;
}

static NSStackView *row(NSArray<NSView *> *views) {
    NSStackView *stack = [NSStackView stackViewWithViews:views];
    stack.spacing = 8;
    return stack;
}

static NSStackView *column(NSArray<NSView *> *views) {
    NSStackView *stack = [NSStackView stackViewWithViews:views];
    stack.orientation = NSUserInterfaceLayoutOrientationVertical;
    stack.alignment = NSLayoutAttributeLeading;
    stack.spacing = 6;
    return stack;
}

/* Label-and-control rows with right-aligned labels. NSNull is a separator. */
static NSGridView *form(NSArray *rows) {
    NSGridView *grid = [[NSGridView alloc] init];
    grid.rowSpacing = 12;
    grid.columnSpacing = 8;
    for (id spec in rows) {
        if (spec == NSNull.null) {
            NSBox *line = [[NSBox alloc] init];
            line.boxType = NSBoxSeparator;
            NSGridRow *separator = [grid addRowWithViews:@[ line, NSGridCell.emptyContentView ]];
            [separator mergeCellsInRange:NSMakeRange(0, 2)];
            separator.topPadding = separator.bottomPadding = 4;
            continue;
        }
        NSString *title = spec[0];
        NSView *label = title.length ? [NSTextField labelWithString:title] : NSGridCell.emptyContentView;
        [grid addRowWithViews:@[ label, spec[1] ]];
    }
    [grid columnAtIndex:0].xPlacement = NSGridCellPlacementTrailing;
    grid.rowAlignment = NSGridRowAlignmentFirstBaseline;
    return grid;
}

static NSString *const DonateURL = @"https://ko-fi.com/vantalter";
static NSString *const ProjectURL = @"https://github.com/vantalter/runberth";

static NSImage *symbol(NSString *name, NSString *description) {
    return [NSImage imageWithSystemSymbolName:name accessibilityDescription:description];
}


/* A tab: its content, centred. */
static NSTabViewItem *pane(NSString *title, NSImage *image, NSView *content) {
    NSViewController *controller = [[NSViewController alloc] init];
    controller.title = title;
    NSView *view = [[NSView alloc] init];
    content.translatesAutoresizingMaskIntoConstraints = NO;
    [view addSubview:content];
    // Centred at the top. The window takes each tab's size as it shows,
    // growing or shrinking smoothly; the margins give way meanwhile, below
    // the window's own size, so a larger tab never makes the window jump to
    // its size before the animation does.
    NSLayoutConstraint *leading = [content.leadingAnchor constraintGreaterThanOrEqualToAnchor:view.leadingAnchor constant:30];
    NSLayoutConstraint *bottom = [content.bottomAnchor constraintLessThanOrEqualToAnchor:view.bottomAnchor constant:-20];
    leading.priority = bottom.priority = NSLayoutPriorityWindowSizeStayPut - 10;
    [NSLayoutConstraint activateConstraints:@[
        [content.topAnchor constraintEqualToAnchor:view.topAnchor constant:20],
        [content.centerXAnchor constraintEqualToAnchor:view.centerXAnchor],
        leading,
        bottom,
    ]];
    controller.view = view;
    NSTabViewItem *item = [NSTabViewItem tabViewItemWithViewController:controller];
    item.image = image;
    return item;
}

/* A tab's content size, measured from the content rather than the tab's
 * view, which keeps the size it was last given. */
static NSSize fittingTab(NSTabViewItem *item) {
    NSView *content = item.viewController.view.subviews.firstObject;
    [content layoutSubtreeIfNeeded];
    return content.fittingSize;
}

/* A status line that always takes one line, empty or not, so a message
 * never changes the window's size; a long one is cut short, and the full
 * text shows on hover. */
static NSTextField *statusLine(CGFloat width) {
    NSTextField *label = [NSTextField labelWithString:@" "];
    label.font = [NSFont systemFontOfSize:NSFont.smallSystemFontSize];
    label.textColor = NSColor.secondaryLabelColor;
    label.lineBreakMode = NSLineBreakByTruncatingTail;
    label.maximumNumberOfLines = 1;
    label.usesSingleLineMode = YES;
    [label.widthAnchor constraintEqualToConstant:width].active = YES;
    // One line high whatever it is given, so no text can resize the window.
    [label.heightAnchor constraintEqualToConstant:ceil(label.font.ascender - label.font.descender +
                                                       label.font.leading) + 2]
        .active = YES;
    return label;
}

/* The app's state colours, one shade for light mode and one for dark, each
 * readable as text and icons on the window's background: green for work
 * that ended well, red for errors, failures, and destructive actions, and
 * amber for warnings and advice. */
static NSColor *adaptiveColor(unsigned light, unsigned dark) {
    return [NSColor colorWithName:nil
                  dynamicProvider:^NSColor *(NSAppearance *appearance) {
                    BOOL isDark = [appearance bestMatchFromAppearancesWithNames:@[
                        NSAppearanceNameAqua, NSAppearanceNameDarkAqua
                    ]] == NSAppearanceNameDarkAqua;
                    unsigned rgb = isDark ? dark : light;
                    return [NSColor colorWithSRGBRed:(rgb >> 16 & 0xff) / 255.0
                                               green:(rgb >> 8 & 0xff) / 255.0
                                                blue:(rgb & 0xff) / 255.0
                                               alpha:1];
                  }];
}
static NSColor *successColor(void) {
    return adaptiveColor(0x176B37, 0x8BDF9C);
}
static NSColor *errorColor(void) {
    return adaptiveColor(0xA51D24, 0xFF9B96);
}
static NSColor *warningColor(void) {
    return adaptiveColor(0x85500A, 0xFFD080);
}

static void setStatus(NSTextField *label, NSString *text, BOOL ok) {
    // A status is one line: breaks inside it, such as a progress counter's
    // carriage returns, become spaces.
    NSArray<NSString *> *parts =
        [text componentsSeparatedByCharactersInSet:NSCharacterSet.newlineCharacterSet];
    text = [[parts filteredArrayUsingPredicate:[NSPredicate predicateWithFormat:@"length > 0"]]
        componentsJoinedByString:@" "];
    // A space keeps the line's height while it is empty.
    label.stringValue = text.length ? text : @" ";
    label.toolTip = text.length ? text : nil;
    label.textColor = ok ? NSColor.secondaryLabelColor : errorColor();
}

/* The Activity window: an entry for each piece of work, running or
 * recently ended, newest first. Each shows what it does and on which
 * server, how long it has taken, its step and a bar when the work numbers
 * its steps, and under Operation details what it printed. */

/* "00:24", or "1:02:03" past an hour. */
static NSString *elapsedClock(long seconds) {
    if (seconds < 0)
        seconds = 0;
    if (seconds >= 3600)
        return [NSString stringWithFormat:@"%ld:%02ld:%02ld", seconds / 3600, seconds / 60 % 60, seconds % 60];
    return [NSString stringWithFormat:@"%02ld:%02ld", seconds / 60, seconds % 60];
}

/* "1 minute, 4 seconds", for VoiceOver, which reads "01:04" poorly. */
static NSString *spokenDuration(long seconds) {
    static NSDateComponentsFormatter *formatter;
    if (!formatter) {
        formatter = [[NSDateComponentsFormatter alloc] init];
        formatter.unitsStyle = NSDateComponentsFormatterUnitsStyleFull;
        formatter.allowedUnits = NSCalendarUnitHour | NSCalendarUnitMinute | NSCalendarUnitSecond;
    }
    return [formatter stringFromTimeInterval:MAX(seconds, 0)] ?: @"";
}

/* A rounded box, drawn in the system's colours in light and dark mode. */
static NSBox *roundedBox(NSColor *fill, CGFloat radius) {
    NSBox *box = [[NSBox alloc] init];
    box.boxType = NSBoxCustom;
    box.titlePosition = NSNoTitle;
    box.fillColor = fill;
    box.borderColor = NSColor.clearColor;
    box.borderWidth = 0;
    box.cornerRadius = radius;
    box.contentViewMargins = NSZeroSize;
    return box;
}

static NSBox *ruleLine(void) {
    NSBox *line = [[NSBox alloc] init];
    line.boxType = NSBoxSeparator;
    return line;
}


/* A thin turning ring, the spinner of work under way. It holds still with
 * Reduce Motion on. */
@interface RingSpinner : NSView
@property CAShapeLayer *ring;
@property(nonatomic) BOOL spinning;
@end
@implementation RingSpinner
- (instancetype)initWithFrame:(NSRect)frame {
    if ((self = [super initWithFrame:frame])) {
        self.wantsLayer = YES;
        self.ring = [CAShapeLayer layer];
        self.ring.fillColor = NSColor.clearColor.CGColor;
        self.ring.lineWidth = 2.5;
        self.ring.lineCap = kCALineCapRound;
        self.ring.strokeStart = 0;
        self.ring.strokeEnd = 0.8;
        [self.layer addSublayer:self.ring];
    }
    return self;
}
- (void)layout {
    [super layout];
    self.ring.frame = self.bounds;
    CGFloat inset = self.ring.lineWidth / 2 + 1;
    CGPathRef path = CGPathCreateWithEllipseInRect(CGRectInset(self.bounds, inset, inset), NULL);
    self.ring.path = path;
    CGPathRelease(path);
    [self updateColor];
}
- (void)updateColor {
    [self.effectiveAppearance performAsCurrentDrawingAppearance:^{
      self.ring.strokeColor = NSColor.secondaryLabelColor.CGColor;
    }];
}
- (void)viewDidChangeEffectiveAppearance {
    [super viewDidChangeEffectiveAppearance];
    [self updateColor];
}
/* For VoiceOver, an indeterminate progress indicator. */
- (BOOL)isAccessibilityElement {
    return !self.hidden;
}
- (NSAccessibilityRole)accessibilityRole {
    return NSAccessibilityProgressIndicatorRole;
}
- (NSString *)accessibilityLabel {
    return @"In progress";
}
- (void)setSpinning:(BOOL)spinning {
    if (_spinning == spinning && (!spinning || [self.ring animationForKey:@"turn"]))
        return;
    _spinning = spinning;
    self.hidden = !spinning;
    [self.ring removeAnimationForKey:@"turn"];
    if (!spinning || NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion)
        return;
    CABasicAnimation *turn = [CABasicAnimation animationWithKeyPath:@"transform.rotation.z"];
    turn.fromValue = @0;
    turn.toValue = @(-2 * M_PI);
    turn.duration = 1;
    turn.repeatCount = HUGE_VALF;
    [self.ring addAnimation:turn forKey:@"turn"];
}
@end

static NSTextField *textLabel(CGFloat size, NSFontWeight weight, NSColor *color) {
    NSTextField *text = [NSTextField labelWithString:@""];
    text.font = [NSFont systemFontOfSize:size weight:weight];
    text.textColor = color;
    text.lineBreakMode = NSLineBreakByTruncatingTail;
    [text setContentCompressionResistancePriority:NSLayoutPriorityDefaultLow
                                   forOrientation:NSLayoutConstraintOrientationHorizontal];
    return text;
}

static NSStackView *stackOf(NSArray<NSView *> *views, NSUserInterfaceLayoutOrientation orientation,
                          NSLayoutAttribute alignment, CGFloat spacing) {
    NSStackView *view = [NSStackView stackViewWithViews:views];
    view.orientation = orientation;
    view.alignment = alignment;
    view.spacing = spacing;
    return view;
}

static NSView *flexibleGap(void) {
    NSView *gap = [[NSView alloc] init];
    [gap setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
    return gap;
}

/* The window's padding around its entries, and its default and least
 * content widths; entries take the rest of the width as it is resized. */
static const CGFloat ActivityPadding = 20;
static const CGFloat ActivityWidth = 560;
static const CGFloat ActivityMinimumWidth = 440;

/* The log's text size, which ⌘+, ⌘− and ⌘0 change, kept across launches. */
static NSString *const LogFontSizeKey = @"ActivityLogFontSize";
static CGFloat logFontSize(void) {
    CGFloat size = [NSUserDefaults.standardUserDefaults doubleForKey:LogFontSizeKey];
    return size >= 10 && size <= 18 ? size : 11;
}

/* Titles without "on the server" or "from the server": the line beneath
 * names the server. */
static NSString *shortTitle(NSString *title) {
    for (NSString *tail in @[ @" on the server", @" from the server" ])
        if ([title hasSuffix:tail])
            return [title substringToIndex:title.length - tail.length];
    return title;
}

@interface ActivityEntry : NSObject
@property NSStackView *view;
@property RingSpinner *spinner;
@property NSImageView *icon;
@property NSTextField *title, *target, *timer, *stepName, *stepCount, *status;
@property NSProgressIndicator *bar;
@property NSView *progress, *dot;
@property NSBox *rule;
@property NSButton *disclosure, *detailsButton, *clipboardButton;
@property NSStackView *detailsRow, *footer;
@property NSBox *log;
@property NSScrollView *outputScroll;
@property NSTextView *output;
/* What the output shows now, so an unchanged update keeps the selection. */
@property NSString *shownOutput;
/* Whether the log keeps its newest line in view: on until scrolled up. */
@property BOOL following;
/* While the log scrolls itself, which is no reason to stop following. */
@property BOOL scrollingToEnd;
/* When it started, ended, and last printed, in seconds since the epoch;
 * ended is nil while it runs, and the timer ticks on its own. */
@property NSNumber *started, *ended, *heard;
/* How the work ended, for the footer's dot: succeeded, or ended with a
 * next step to take, which is neither a success nor an error. */
@property BOOL succeeded, notice;
/* Whether it ran when last shown, so its end is announced once. */
@property BOOL wasRunning;
/* The activity it shows, to restyle the log when its text size changes. */
@property NSDictionary *activity;
/* Called when the entry's height changes, so the window fits it. */
@property(copy) void (^resized)(void);
@end

@implementation ActivityEntry
- (instancetype)init {
    if ((self = [super init])) {
        // Head: the ring or the result's symbol, what it does and where,
        // and the time on the right.
        self.spinner = [[RingSpinner alloc] initWithFrame:NSMakeRect(0, 0, 20, 20)];
        self.icon = [[NSImageView alloc] init];
        self.icon.symbolConfiguration = [NSImageSymbolConfiguration configurationWithPointSize:18
                                                                                       weight:NSFontWeightRegular];
        NSView *slot = [[NSView alloc] init];
        for (NSView *part in @[ self.spinner, self.icon ]) {
            part.translatesAutoresizingMaskIntoConstraints = NO;
            [slot addSubview:part];
            [NSLayoutConstraint activateConstraints:@[
                [part.centerXAnchor constraintEqualToAnchor:slot.centerXAnchor],
                [part.centerYAnchor constraintEqualToAnchor:slot.centerYAnchor],
            ]];
        }
        [NSLayoutConstraint activateConstraints:@[
            [self.spinner.widthAnchor constraintEqualToConstant:20],
            [self.spinner.heightAnchor constraintEqualToConstant:20],
            [slot.widthAnchor constraintEqualToConstant:22],
            [slot.heightAnchor constraintEqualToConstant:22],
        ]];
        self.title = textLabel(17, NSFontWeightSemibold, NSColor.labelColor);
        self.target = textLabel(12, NSFontWeightRegular, NSColor.secondaryLabelColor);
        self.timer = textLabel(13, NSFontWeightMedium, NSColor.secondaryLabelColor);
        self.timer.font = [NSFont monospacedDigitSystemFontOfSize:13 weight:NSFontWeightMedium];
        // A fixed place at the right, room for an hour's "1:02:03", so a
        // new digit never moves it or the title.
        self.timer.alignment = NSTextAlignmentRight;
        [self.timer.widthAnchor constraintEqualToConstant:64].active = YES;
        NSStackView *texts = stackOf(@[ self.title, self.target ], NSUserInterfaceLayoutOrientationVertical,
                                   NSLayoutAttributeLeading, 4);
        NSStackView *head = stackOf(@[ slot, texts, flexibleGap(), self.timer ],
                                  NSUserInterfaceLayoutOrientationHorizontal, NSLayoutAttributeTop, 12);
        // The ring and the time beside the title's line.
        [slot.centerYAnchor constraintEqualToAnchor:self.title.centerYAnchor].active = YES;
        [self.timer.firstBaselineAnchor constraintEqualToAnchor:self.title.firstBaselineAnchor].active = YES;

        // Steps, when the work numbers them: the bar of steps finished, the
        // current one's name, and which of how many it is.
        self.bar = [[NSProgressIndicator alloc] init];
        self.bar.style = NSProgressIndicatorStyleBar;
        self.bar.indeterminate = NO;
        self.bar.minValue = 0;
        self.bar.maxValue = 1;
        self.stepName = textLabel(12, NSFontWeightRegular, NSColor.secondaryLabelColor);
        self.stepCount = textLabel(12, NSFontWeightMedium, NSColor.secondaryLabelColor);
        // Fixed-width digits, so "Step 9 of 12" never shifts as it counts.
        self.stepCount.font = [NSFont monospacedDigitSystemFontOfSize:12 weight:NSFontWeightMedium];
        [self.stepCount setContentCompressionResistancePriority:NSLayoutPriorityRequired
                                                 forOrientation:NSLayoutConstraintOrientationHorizontal];
        NSStackView *stepRow = stackOf(@[ self.stepName, flexibleGap(), self.stepCount ],
                                     NSUserInterfaceLayoutOrientationHorizontal, NSLayoutAttributeFirstBaseline, 12);
        self.progress = stackOf(@[ self.bar, stepRow ], NSUserInterfaceLayoutOrientationVertical,
                              NSLayoutAttributeLeading, 6);
        for (NSView *part in @[ self.bar, stepRow ])
            [part.widthAnchor constraintEqualToAnchor:self.progress.widthAnchor].active = YES;

        self.rule = ruleLine();

        // Operation details: the triangle and its words open the log
        // together, with Copy logs on the right.
        self.disclosure = [[NSButton alloc] init];
        self.disclosure.bezelStyle = NSBezelStyleDisclosure;
        [self.disclosure setButtonType:NSButtonTypePushOnPushOff];
        self.disclosure.title = @"";
        self.disclosure.target = self;
        self.disclosure.action = @selector(toggle:);
        self.disclosure.accessibilityLabel = @"Operation details";
        self.detailsButton = [NSButton buttonWithTitle:@"Operation details" target:self action:@selector(toggleByTitle:)];
        self.detailsButton.bordered = NO;
        self.detailsButton.font = [NSFont systemFontOfSize:13 weight:NSFontWeightMedium];
        self.clipboardButton = [NSButton buttonWithTitle:@"Copy logs"
                                                   image:[NSImage imageWithSystemSymbolName:@"doc.on.doc"
                                                                   accessibilityDescription:nil]
                                                  target:self
                                                  action:@selector(copyOutput:)];
        self.clipboardButton.imagePosition = NSImageLeading;
        self.clipboardButton.controlSize = NSControlSizeSmall;
        self.clipboardButton.font = [NSFont systemFontOfSize:12];
        self.clipboardButton.toolTip = @"Copies the selected text, or all of the output";
        self.clipboardButton.hidden = YES;
        self.detailsRow = stackOf(@[ self.disclosure, self.detailsButton, flexibleGap(), self.clipboardButton ],
                                NSUserInterfaceLayoutOrientationHorizontal, NSLayoutAttributeCenterY, 4);

        // The log: what the work printed, step lines as headings.
        self.outputScroll = [NSTextView scrollableTextView];
        self.outputScroll.drawsBackground = NO;
        self.outputScroll.borderType = NSNoBorder;
        self.output = self.outputScroll.documentView;
        self.output.editable = NO;
        self.output.selectable = YES;
        self.output.drawsBackground = NO;
        self.output.textContainerInset = NSZeroSize;
        self.outputScroll.contentView.postsBoundsChangedNotifications = YES;
        [NSNotificationCenter.defaultCenter addObserver:self
                                               selector:@selector(outputScrolled:)
                                                   name:NSViewBoundsDidChangeNotification
                                                 object:self.outputScroll.contentView];
        self.log = roundedBox(NSColor.textBackgroundColor, 8);
        self.outputScroll.translatesAutoresizingMaskIntoConstraints = NO;
        [self.log.contentView addSubview:self.outputScroll];
        [NSLayoutConstraint activateConstraints:@[
            [self.outputScroll.topAnchor constraintEqualToAnchor:self.log.contentView.topAnchor constant:10],
            [self.outputScroll.bottomAnchor constraintEqualToAnchor:self.log.contentView.bottomAnchor constant:-10],
            [self.outputScroll.leadingAnchor constraintEqualToAnchor:self.log.contentView.leadingAnchor constant:12],
            [self.outputScroll.trailingAnchor constraintEqualToAnchor:self.log.contentView.trailingAnchor constant:-12],
            [self.outputScroll.heightAnchor constraintGreaterThanOrEqualToConstant:120],
        ]];
        // 240 high to start; resizing the window grows or shrinks it.
        NSLayoutConstraint *preferred = [self.outputScroll.heightAnchor constraintEqualToConstant:240];
        preferred.priority = NSLayoutPriorityDefaultLow;
        preferred.active = YES;
        [self.log setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationVertical];
        self.log.hidden = YES;

        // Under the log: whether lines still arrive.
        self.dot = [[NSView alloc] init];
        self.dot.wantsLayer = YES;
        self.dot.layer.cornerRadius = 3;
        [NSLayoutConstraint activateConstraints:@[
            [self.dot.widthAnchor constraintEqualToConstant:6],
            [self.dot.heightAnchor constraintEqualToConstant:6],
        ]];
        self.status = textLabel(11, NSFontWeightRegular, NSColor.secondaryLabelColor);
        // The dot repeats the words beside it.
        self.dot.accessibilityElement = NO;
        self.footer = stackOf(@[ self.dot, self.status ],
                            NSUserInterfaceLayoutOrientationHorizontal, NSLayoutAttributeCenterY, 6);
        self.footer.hidden = YES;
        self.following = YES;

        self.view = stackOf(@[ head, self.progress, self.rule, self.detailsRow, self.log, self.footer ],
                          NSUserInterfaceLayoutOrientationVertical, NSLayoutAttributeLeading, 16);
        self.view.distribution = NSStackViewDistributionFill;
        [self.view setCustomSpacing:16 afterView:head];
        [self.view setCustomSpacing:16 afterView:self.progress];
        [self.view setCustomSpacing:8 afterView:self.detailsRow];
        [self.view setCustomSpacing:10 afterView:self.log];
        for (NSView *part in @[ head, self.progress, self.rule, self.detailsRow, self.log, self.footer ])
            [part.widthAnchor constraintEqualToAnchor:self.view.widthAnchor].active = YES;
        // Only the log takes height the window is given.
        for (NSView *part in @[ head, self.progress, self.rule, self.detailsRow, self.footer ])
            [part setContentHuggingPriority:NSLayoutPriorityDefaultHigh
                             forOrientation:NSLayoutConstraintOrientationVertical];
    }
    return self;
}
- (void)dealloc {
    [NSNotificationCenter.defaultCenter removeObserver:self];
}
/* Whether the output shows its last line. */
- (BOOL)atLatest {
    NSClipView *clip = self.outputScroll.contentView;
    return NSMaxY(clip.bounds) >= NSHeight(self.output.frame) - 4;
}
/* Scrolling up to read stops following; scrolling back down resumes. */
- (void)outputScrolled:(NSNotification *)notification {
    if (!self.scrollingToEnd)
        self.following = [self atLatest];
}
/* The newest line in view, once the text is laid out: new text is laid
 * out lazily, and scrolling before that would stop at the old end. */
- (void)scrollToEnd {
    self.scrollingToEnd = YES;
    [self.output.layoutManager ensureLayoutForTextContainer:self.output.textContainer];
    [self.output scrollRangeToVisible:NSMakeRange(self.output.string.length, 0)];
    self.scrollingToEnd = NO;
}
- (void)copyOutput:(id)sender {
    NSRange selected = self.output.selectedRange;
    NSString *text = selected.length ? [self.output.string substringWithRange:selected] : self.output.string;
    [NSPasteboard.generalPasteboard clearContents];
    [NSPasteboard.generalPasteboard setString:text forType:NSPasteboardTypeString];
    self.clipboardButton.title = @"Copied";
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.5 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
      self.clipboardButton.title = @"Copy logs";
    });
}
- (void)toggle:(id)sender {
    BOOL open = self.disclosure.state == NSControlStateValueOn;
    self.log.hidden = !open;
    self.footer.hidden = !open;
    self.clipboardButton.hidden = !open;
    if (open && self.following) {
        [self.view layoutSubtreeIfNeeded];
        [self scrollToEnd];
    }
    if (self.resized)
        self.resized();
}
- (void)toggleByTitle:(id)sender {
    self.disclosure.state = self.disclosure.state == NSControlStateValueOn ? NSControlStateValueOff : NSControlStateValueOn;
    [self toggle:sender];
}
/* Each second: the time taken, up to now while it runs, then fixed; and
 * whether lines still arrive. */
- (void)tick {
    long now = (long)NSDate.date.timeIntervalSince1970;
    long end = self.ended ? self.ended.longValue : now;
    self.timer.stringValue = elapsedClock(end - self.started.longValue);
    self.timer.accessibilityLabel = [NSString
        stringWithFormat:@"%@ %@", self.ended ? @"Took" : @"Elapsed", spokenDuration(end - self.started.longValue)];
    NSColor *dot = NSColor.tertiaryLabelColor;
    NSString *status;
    if (self.ended) {
        status = self.succeeded ? @"Completed" : @"Failed";
        dot = self.notice ? NSColor.tertiaryLabelColor : self.succeeded ? successColor() : errorColor();
    } else if (!self.heard) {
        status = @"Waiting for output";
    } else if (now - self.heard.longValue < 3) {
        status = @"Receiving output";
        dot = successColor();
    } else {
        // Quiet is not failure: a long package install prints little.
        status = [NSString stringWithFormat:@"No new output for %@", elapsedClock(now - self.heard.longValue)];
    }
    self.status.stringValue = status;
    [self.view.effectiveAppearance performAsCurrentDrawingAppearance:^{
      self.dot.layer.backgroundColor = dot.CGColor;
    }];
}
/* The log in the system's monospaced font, which keeps the server's
 * columns, tables, and indentation as printed: step lines, as `[4/7]
 * Checking the server`, are headings, earlier ones dimmed and the current
 * one medium, with what each printed indented beneath; advice and warnings
 * are amber, errors red, and once the work ends its result follows in green
 * or red. */
- (NSAttributedString *)styledOutput:(NSString *)tail running:(BOOL)running ending:(NSString *)ending ok:(BOOL)ok {
    CGFloat size = logFontSize();
    NSMutableParagraphStyle *plain = [[NSMutableParagraphStyle alloc] init];
    plain.lineSpacing = 2;
    NSMutableParagraphStyle *indented = [plain mutableCopy];
    indented.firstLineHeadIndent = 16;
    indented.headIndent = 16;
    NSArray<NSString *> *lines = tail.length ? [tail componentsSeparatedByString:@"\n"] : @[];
    NSUInteger lastStep = NSNotFound;
    for (NSUInteger index = 0; index < lines.count; index++)
        if ([lines[index] hasPrefix:@"["] && [lines[index] rangeOfString:@"] "].location != NSNotFound &&
            [lines[index] rangeOfString:@"/"].location < [lines[index] rangeOfString:@"] "].location)
            lastStep = index;
    NSMutableAttributedString *text = [[NSMutableAttributedString alloc] init];
    BOOL underStep = NO;
    for (NSUInteger index = 0; index < lines.count; index++) {
        NSString *line = lines[index];
        NSRange close = [line rangeOfString:@"] "];
        BOOL step = [line hasPrefix:@"["] && close.location != NSNotFound &&
                    [line rangeOfString:@"/"].location < close.location;
        NSColor *color = NSColor.labelColor;
        NSFontWeight weight = NSFontWeightRegular;
        NSString *lower = line.lowercaseString;
        if (step) {
            underStep = YES;
            if (index == lastStep && running)
                weight = NSFontWeightMedium;
            else
                color = NSColor.secondaryLabelColor;
        } else if ([lower hasPrefix:@"warning"]) {
            color = warningColor();
            weight = NSFontWeightMedium;
        } else if ([line hasPrefix:@"Recommendation"]) {
            color = warningColor();
        } else if ([lower hasPrefix:@"error"] || [line hasPrefix:@"✗"]) {
            color = errorColor();
        }
        NSString *piece = [NSString stringWithFormat:@"%@%@", text.length ? @"\n" : @"", line];
        [text appendAttributedString:[[NSAttributedString alloc]
                                         initWithString:piece
                                             attributes:@{
                                                 NSFontAttributeName : [NSFont monospacedSystemFontOfSize:size weight:weight],
                                                 NSForegroundColorAttributeName : color,
                                                 NSParagraphStyleAttributeName : step || !underStep ? plain : indented,
                                             }]];
    }
    if (ending.length) {
        NSString *piece = [NSString stringWithFormat:@"%@%@", text.length ? @"\n\n" : @"", ending];
        [text appendAttributedString:[[NSAttributedString alloc]
                                         initWithString:piece
                                             attributes:@{
                                                 NSFontAttributeName : [NSFont monospacedSystemFontOfSize:size weight:NSFontWeightSemibold],
                                                 NSForegroundColorAttributeName : self.notice ? NSColor.labelColor
                                                                                 : ok      ? successColor()
                                                                                           : errorColor(),
                                                 NSParagraphStyleAttributeName : plain,
                                             }]];
    }
    return text;
}
/* The log again in its current text size. */
- (void)restyle {
    self.shownOutput = nil;
    if (self.activity)
        [self show:self.activity];
}
- (void)show:(NSDictionary *)activity {
    self.activity = activity;
    BOOL running = [activity[@"running"] boolValue];
    BOOL ok = [activity[@"ok"] boolValue];
    self.succeeded = ok;
    BOOL notice = [activity[@"notice"] boolValue];
    self.notice = notice;
    NSArray *progress = [activity[@"progress"] isKindOfClass:NSArray.class] ? activity[@"progress"] : nil;

    // Running: what it does. Ended: how, with the detail beneath, from a
    // result such as "Couldn't connect aerofoil: GitHub rejected it" or
    // "Connected: Runberth 0.2.5, 2 repositories".
    NSString *title = activity[@"title"] ?: @"", *reason = @"";
    if (!running) {
        NSString *result = activity[@"result"] ?: @"";
        NSRange colon = [result rangeOfString:@": "];
        if (colon.location != NSNotFound) {
            title = [result substringToIndex:colon.location];
            reason = [result substringFromIndex:NSMaxRange(colon)];
        } else if (result.length) {
            title = result;
        }
    }
    title = shortTitle(title);
    self.title.stringValue = title;
    self.title.toolTip = title;
    NSString *target = activity[@"target"] ?: @"";
    self.target.stringValue = target;
    self.target.hidden = target.length == 0;
    self.started = activity[@"started"];
    self.ended = [activity[@"finished"] isKindOfClass:NSNumber.class] ? activity[@"finished"] : nil;
    self.heard = [activity[@"heard"] isKindOfClass:NSNumber.class] ? activity[@"heard"] : nil;
    [self tick];

    self.spinner.spinning = running;
    self.icon.hidden = running;
    // Its end, said once by VoiceOver, not every second it runs.
    if (self.wasRunning && !running)
        NSAccessibilityPostNotificationWithUserInfo(NSApp.mainWindow ?: (id)self.view,
                                                    NSAccessibilityAnnouncementRequestedNotification, @{
                                                        NSAccessibilityAnnouncementKey : activity[@"result"] ?: title,
                                                        NSAccessibilityPriorityKey : @(NSAccessibilityPriorityHigh),
                                                    });
    self.wasRunning = running;
    if (!running) {
        // A notice, as a reachable server without Runberth, is information
        // with a next step: neither a check nor a cross.
        NSString *symbol = notice ? @"info.circle.fill" : ok ? @"checkmark.circle.fill" : @"xmark.circle.fill";
        self.icon.image = [NSImage imageWithSystemSymbolName:symbol
                                    accessibilityDescription:notice ? @"Information" : ok ? @"Done" : @"Failed"];
        self.icon.contentTintColor = notice ? NSColor.controlAccentColor : ok ? successColor() : errorColor();
    }

    // The steps finished fill the bar: on the third of seven, two sevenths,
    // so it is never full before the work reports it is done. Work that
    // numbers no steps shows only its title; ended work, the detail after
    // its result's colon: a failure's reason in red, a success's in grey.
    BOOL stepped = running && progress;
    self.bar.hidden = !stepped;
    self.stepCount.hidden = !stepped;
    if (stepped) {
        self.bar.doubleValue = ([progress[0] doubleValue] - 1) / [progress[1] doubleValue];
        NSString *step = activity[@"step"] ?: @"";
        self.stepName.stringValue = step.length ? [step stringByAppendingString:@"…"] : @"";
        self.stepName.font = [NSFont systemFontOfSize:12];
        self.stepName.textColor = NSColor.secondaryLabelColor;
        self.stepCount.stringValue = [NSString stringWithFormat:@"Step %@ of %@", progress[0], progress[1]];
        // The bar measures finished steps; said as the step under way.
        self.bar.accessibilityValueDescription = self.stepCount.stringValue;
    } else {
        self.stepName.stringValue = reason;
        self.stepName.textColor = ok ? NSColor.secondaryLabelColor : errorColor();
        // A reason is read, not glanced at: a size up from a step's name.
        self.stepName.font = [NSFont systemFontOfSize:13];
    }
    self.stepName.toolTip = self.stepName.stringValue.length ? self.stepName.stringValue : nil;
    self.progress.hidden = !stepped && reason.length == 0;

    // The log, kept at its newest line unless scrolled back to read.
    NSString *tail = activity[@"tail"] ?: @"";
    NSString *ending = running ? @"" : [NSString stringWithFormat:@"%@ %@ · took %@",
                                                                   notice ? @"ⓘ" : ok ? @"✓" : @"✗",
                                                                   activity[@"result"] ?: @"", self.timer.stringValue];
    NSString *shown = [NSString stringWithFormat:@"%@\n%@\n%@", tail, ending, progress ?: @""];
    if (![self.shownOutput isEqualToString:shown]) {
        // Replacing the text moves the view; whether to follow is decided
        // before that.
        BOOL following = self.following;
        NSPoint reading = self.outputScroll.contentView.bounds.origin;
        self.scrollingToEnd = YES;
        [self.output.textStorage setAttributedString:[self styledOutput:tail running:running ending:ending ok:ok]];
        self.shownOutput = shown;
        if (following) {
            [self scrollToEnd];
        } else {
            // Scrolled up to read: the view stays on what was being read.
            [self.output.layoutManager ensureLayoutForTextContainer:self.output.textContainer];
            [self.outputScroll.contentView scrollToPoint:reading];
            [self.outputScroll reflectScrolledClipView:self.outputScroll.contentView];
        }
        self.scrollingToEnd = NO;
    }

    // Nothing to open until the work prints a line.
    BOOL detailed = tail.length > 0;
    self.rule.hidden = !detailed;
    self.detailsRow.hidden = !detailed;
    if (!detailed) {
        self.log.hidden = YES;
        self.footer.hidden = YES;
    }
}
@end

@interface ActivityWindow : NSObject <NSWindowDelegate>
@property NSWindow *window;
@property NSStackView *list;
@property NSTextField *empty;
@property NSMutableDictionary<NSNumber *, ActivityEntry *> *entries;
@property NSArray<NSDictionary *> *activities;
/* Ticks the running entries' timers each second while the window shows. */
@property NSTimer *clock;
/* The height the entries asked for last; the window refits only when it
 * changes, so a height the user dragged to stays. */
@property CGFloat fittedHeight;
/* ⌘+, ⌘−, and ⌘0 for the log's text size while the window is key. */
@property id keyMonitor;
@end

@implementation ActivityWindow
- (void)build {
    self.entries = [NSMutableDictionary dictionary];
    self.empty = [NSTextField labelWithString:@"No recent activity"];
    self.empty.textColor = NSColor.secondaryLabelColor;
    self.list = stackOf(@[ self.empty ], NSUserInterfaceLayoutOrientationVertical, NSLayoutAttributeCenterX, 16);
    self.list.distribution = NSStackViewDistributionFill;
    self.list.edgeInsets =
        NSEdgeInsetsMake(ActivityPadding, ActivityPadding, ActivityPadding, ActivityPadding);
    [self.list.widthAnchor constraintGreaterThanOrEqualToConstant:ActivityMinimumWidth].active = YES;
    NSView *content = [[NSView alloc] init];
    self.list.translatesAutoresizingMaskIntoConstraints = NO;
    [content addSubview:self.list];
    // `fit` sizes the window to the entries, growing as details open.
    [NSLayoutConstraint activateConstraints:@[
        [self.list.topAnchor constraintEqualToAnchor:content.topAnchor],
        [self.list.bottomAnchor constraintEqualToAnchor:content.bottomAnchor],
        [self.list.leadingAnchor constraintEqualToAnchor:content.leadingAnchor],
        [self.list.trailingAnchor constraintEqualToAnchor:content.trailingAnchor],
    ]];
    self.window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, ActivityWidth, 160)
                                              styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                                                        NSWindowStyleMaskResizable
                                                backing:NSBackingStoreBuffered
                                                  defer:YES];
    self.window.title = @"Runberth Activity";
    // Tab moves through the disclosures, Copy logs, and the logs in order.
    self.window.autorecalculatesKeyViewLoop = YES;
    self.window.contentView = content;
    self.window.releasedWhenClosed = NO;
    self.window.delegate = self;
    [self.window center];
    __weak ActivityWindow *weakSelf = self;
    self.keyMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown
                                                            handler:^NSEvent *(NSEvent *event) {
                                                              return [weakSelf textSizeKey:event] ? nil : event;
                                                            }];
}
/* ⌘+ or ⌘= larger, ⌘− smaller, ⌘0 back to 11 pt, from 10 to 18 pt. */
- (BOOL)textSizeKey:(NSEvent *)event {
    if (!self.window.keyWindow ||
        (event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask & ~NSEventModifierFlagShift) !=
            NSEventModifierFlagCommand)
        return NO;
    NSString *key = event.charactersIgnoringModifiers;
    CGFloat size = logFontSize();
    if ([key isEqualToString:@"+"] || [key isEqualToString:@"="])
        size = MIN(size + 1, 18);
    else if ([key isEqualToString:@"-"])
        size = MAX(size - 1, 10);
    else if ([key isEqualToString:@"0"])
        size = 11;
    else
        return NO;
    [NSUserDefaults.standardUserDefaults setDouble:size forKey:LogFontSizeKey];
    for (ActivityEntry *entry in self.entries.allValues)
        [entry restyle];
    return YES;
}
- (void)windowWillClose:(NSNotification *)notification {
    [self.clock invalidate];
    self.clock = nil;
}
- (void)update:(NSArray<NSDictionary *> *)activities {
    self.activities = activities;
    if (self.window.visible)
        [self redraw];
}
- (void)redraw {
    NSMutableSet *shown = [NSMutableSet set];
    NSMutableArray<NSView *> *order = [NSMutableArray array];
    // Newest first, a line between each.
    for (NSDictionary *activity in self.activities.reverseObjectEnumerator) {
        NSNumber *key = activity[@"id"];
        ActivityEntry *entry = self.entries[key];
        if (!entry) {
            entry = [[ActivityEntry alloc] init];
            __weak ActivityWindow *window = self;
            entry.resized = ^{
              [window fit];
            };
            self.entries[key] = entry;
        }
        [entry show:activity];
        [shown addObject:key];
        if (order.count)
            [order addObject:ruleLine()];
        [order addObject:entry.view];
    }
    for (NSNumber *key in self.entries.allKeys)
        if (![shown containsObject:key])
            [self.entries removeObjectForKey:key];
    if (!order.count)
        [order addObject:self.empty];
    // Rebuilt only when the entries change, not on every update.
    NSArray *views = [order filteredArrayUsingPredicate:[NSPredicate predicateWithBlock:^BOOL(id view, id __unused bindings) {
                              return ![view isKindOfClass:NSBox.class];
                            }]];
    NSArray *current = [self.list.arrangedSubviews
        filteredArrayUsingPredicate:[NSPredicate predicateWithBlock:^BOOL(id view, id __unused bindings) {
          return ![view isKindOfClass:NSBox.class];
        }]];
    if (![current isEqualToArray:views]) {
        for (NSView *view in self.list.arrangedSubviews.copy)
            [view removeFromSuperview];
        for (NSView *view in order) {
            [self.list addArrangedSubview:view];
            // Entries take the window's width, less its padding.
            if (view != self.empty)
                [view.widthAnchor constraintEqualToAnchor:self.list.widthAnchor constant:-2 * ActivityPadding]
                    .active = YES;
        }
    }
    [self fit];
}
/* The window takes the entries' size, keeping its top edge where it is,
 * so it never shows empty space or cuts an entry short. */
- (void)fit {
    if (!self.window)
        return;
    [self.list layoutSubtreeIfNeeded];
    CGFloat height = self.list.fittingSize.height;
    if (height == self.fittedHeight)
        return;
    self.fittedHeight = height;
    NSRect frame = self.window.frame;
    NSRect content = [self.window contentRectForFrameRect:frame];
    // The width stays as the user left it.
    NSRect fitted = [self.window frameRectForContentRect:NSMakeRect(0, 0, NSWidth(content), height)];
    fitted.origin.x = NSMinX(frame);
    fitted.origin.y = NSMaxY(frame) - NSHeight(fitted);
    [self.window setFrame:fitted display:YES animate:NO];
}
- (void)showActivity:(NSNumber *)activityId {
    if (!self.window)
        [self build];
    [self redraw];
    [NSApp activateIgnoringOtherApps:YES];
    [self.window makeKeyAndOrderFront:nil];
    [self.window orderFrontRegardless];
    if (!self.clock) {
        __weak ActivityWindow *window = self;
        self.clock = [NSTimer scheduledTimerWithTimeInterval:1
                                                     repeats:YES
                                                       block:^(NSTimer *__unused timer) {
                                                         for (ActivityEntry *entry in window.entries.allValues)
                                                             [entry tick];
                                                       }];
        // Keeps ticking while a menu is open or the window is dragged.
        [NSRunLoop.mainRunLoop addTimer:self.clock forMode:NSRunLoopCommonModes];
    }
}
@end

static ActivityWindow *activityWindow(void) {
    static ActivityWindow *shared;
    if (!shared)
        shared = [[ActivityWindow alloc] init];
    return shared;
}

/* Whether work that changes the server runs: an install or update, a
 * cleanup, or a repository's connect, disconnect, or sync. */
static BOOL changeRunning(void) {
    for (NSDictionary *activity in activityWindow().activities) {
        NSString *key = activity[@"key"];
        if ([activity[@"running"] boolValue] &&
            ([key isEqualToString:@"install"] || [key isEqualToString:@"cleanup"] || [key hasPrefix:@"repo:"]))
            return YES;
    }
    return NO;
}

/* Remove Runberth…, a destructive button filled red, in a red-edged panel. While
 * cleanup is unavailable, as on a server without Runberth, the button is
 * disabled and the panel and its icon turn grey; the text stays readable,
 * with the reason beneath it. */
@interface CleanupButton : NSButton
/* Its title, kept when it is redrawn in red or not. */
@property(copy) NSString *label;
@property(weak) NSBox *panel;
@property(weak) NSImageView *icon;
@property(weak) NSTextField *heading;
@end
@implementation CleanupButton
- (void)setEnabled:(BOOL)enabled {
    [super setEnabled:enabled];
    [self restyle];
}
/* An inactive window draws no button colour, so a title meant for the red
 * would vanish on the grey: it follows the window's state. */
- (void)viewDidMoveToWindow {
    [super viewDidMoveToWindow];
    [NSNotificationCenter.defaultCenter removeObserver:self];
    if (!self.window)
        return;
    for (NSNotificationName name in @[ NSWindowDidBecomeKeyNotification, NSWindowDidResignKeyNotification ])
        [NSNotificationCenter.defaultCenter addObserver:self
                                               selector:@selector(windowChanged:)
                                                   name:name
                                                 object:self.window];
    [self restyle];
}
- (void)windowChanged:(NSNotification *)notification {
    [self restyle];
}
- (void)dealloc {
    [NSNotificationCenter.defaultCenter removeObserver:self];
}
/* Filled with the warning mark's red while cleanup is available: white
 * text on the dark red of light mode, near-black on the light red of dark
 * mode, either way readable. */
- (void)restyle {
    BOOL enabled = self.enabled;
    self.hasDestructiveAction = enabled;
    self.bezelColor = enabled ? errorColor() : nil;
    NSColor *onRed = [NSColor colorWithName:nil
                            dynamicProvider:^NSColor *(NSAppearance *appearance) {
                              BOOL dark = [appearance bestMatchFromAppearancesWithNames:@[
                                  NSAppearanceNameAqua, NSAppearanceNameDarkAqua
                              ]] == NSAppearanceNameDarkAqua;
                              return dark ? [NSColor colorWithWhite:0.1 alpha:1] : NSColor.whiteColor;
                            }];
    BOOL red = enabled && self.window.keyWindow;
    NSDictionary *attributes = red ? @{NSForegroundColorAttributeName : onRed, NSFontAttributeName : self.font}
                                   : @{NSFontAttributeName : self.font};
    self.attributedTitle = [[NSAttributedString alloc] initWithString:self.label ?: self.title attributes:attributes];
    NSColor *tint = enabled ? errorColor() : NSColor.tertiaryLabelColor;
    self.panel.fillColor = enabled ? [tint colorWithAlphaComponent:0.07] : NSColor.quaternaryLabelColor;
    self.panel.borderColor = enabled ? [tint colorWithAlphaComponent:0.35] : NSColor.separatorColor;
    self.icon.contentTintColor = tint;
}
@end

/* The plan, grouped: each group's name, then what it removes, so the
 * user can review every resource before confirming. */
static NSAttributedString *planSummary(NSArray<NSDictionary *> *groups) {
    NSMutableAttributedString *text = [[NSMutableAttributedString alloc] init];
    // "•", a tab, then the text, which wrapped lines line up with.
    NSMutableParagraphStyle *item = [[NSMutableParagraphStyle alloc] init];
    item.tabStops = @[ [[NSTextTab alloc] initWithTextAlignment:NSTextAlignmentLeft location:14 options:@{}] ];
    item.defaultTabInterval = 14;
    item.firstLineHeadIndent = 0;
    item.headIndent = 14;
    item.paragraphSpacing = 2;
    NSMutableParagraphStyle *heading = [[NSMutableParagraphStyle alloc] init];
    heading.paragraphSpacingBefore = 8;
    heading.paragraphSpacing = 3;
    for (NSDictionary *group in groups) {
        NSString *title = group[@"title"];
        BOOL kept = [title isEqualToString:@"Not removed"];
        [text appendAttributedString:[[NSAttributedString alloc]
                                         initWithString:[NSString stringWithFormat:@"%@%@\n", text.length ? @"" : @"", title]
                                             attributes:@{
                                                 NSFontAttributeName : [NSFont systemFontOfSize:12 weight:NSFontWeightSemibold],
                                                 NSForegroundColorAttributeName : NSColor.labelColor,
                                                 NSParagraphStyleAttributeName : text.length ? heading : item,
                                             }]];
        for (NSString *entry in group[@"items"])
            [text appendAttributedString:[[NSAttributedString alloc]
                                             initWithString:[NSString stringWithFormat:@"•\t%@\n", entry]
                                                 attributes:@{
                                                     NSFontAttributeName : [NSFont systemFontOfSize:12],
                                                     NSForegroundColorAttributeName :
                                                         kept ? NSColor.secondaryLabelColor : NSColor.labelColor,
                                                     NSParagraphStyleAttributeName : item,
                                                 }]];
    }
    return text;
}

/* A scrolling, selectable text view of a fixed size, for the sheet. */
static NSScrollView *readingView(CGFloat height) {
    NSScrollView *scroll = [NSTextView scrollableTextView];
    scroll.borderType = NSBezelBorder;
    NSTextView *text = scroll.documentView;
    text.editable = NO;
    text.textContainerInset = NSMakeSize(6, 6);
    [NSLayoutConstraint activateConstraints:@[
        [scroll.widthAnchor constraintEqualToConstant:460],
        [scroll.heightAnchor constraintEqualToConstant:height],
    ]];
    return scroll;
}

/* A sheet that Escape cancels, with Cancel also the Return default. */
@interface CleanupSheet : NSWindow
@end
@implementation CleanupSheet
- (void)cancelOperation:(id)sender {
    [self.sheetParent endSheet:self returnCode:NSModalResponseCancel];
}
@end

/* The Settings tabs, which say when another is chosen, so the window can
 * take that tab's height. */
@interface SettingsTabs : NSTabViewController
@property(copy) void (^selected)(void);
@end
@implementation SettingsTabs
- (void)tabView:(NSTabView *)tabView didSelectTabViewItem:(NSTabViewItem *)item {
    [super tabView:tabView didSelectTabViewItem:item];
    if (self.selected)
        self.selected();
}
@end

/* Server, GitHub, and General tabs. Edits are saved to settings.json shortly
 * after typing stops; Rust validates them and reports problems back. */
@interface Settings : NSObject <NSWindowDelegate, NSTextFieldDelegate>
@property NSWindow *window;
@property NSTextField *host, *user, *port, *key, *tokenCommand, *interval;
@property NSSecureTextField *token;
@property NSPopUpButton *notifications;
@property NSButton *loginBox, *updatesBox, *checkNow;
@property NSPopUpButton *checkInterval;
@property NSTextField *lastChecked;
/* The rows that only Sparkle can fill: the check interval and last check. */
@property NSArray<NSGridRow *> *sparkleRows;
@property NSTextField *tokenState, *loginNote, *version, *settingsPath;
/* Under the token field while a token command overrides the stored token. */
@property NSTextField *tokenSource;
@property BOOL tokenStored;
/* Install Runberth… on a server without Runberth, Update Server… on one
 * with it; see refreshServer. */
@property NSButton *installButton;
/* The install options in their sheet. */
@property NSPopUpButton *installSwap;
@property NSButton *installOnDemand;
/* Enabled only when there is a token to save, or a stored one to remove. */
@property NSButton *saveTokenButton, *removeTokenButton;
/* A typed token is on its way to the keychain: once it is stored, the field
 * shows dots again; if storing fails, it keeps what was typed. */
@property BOOL savingToken;
/* Whether macOS lets the app show notifications. */
@property NSTextField *notificationsStatus;
/* Whether `runberth` in /usr/local/bin is this app's command. */
@property NSTextField *commandLineStatus;
/* Installs the command, or removes the app's link once it is installed. */
@property NSButton *commandLineButton;

@property NSButton *cleanupButton;
/* In the cleanup sheet: the raw plan's disclosure, and what opens it. */
@property NSButton *rawPlanDisclosure;
@property(copy) void (^rawPlanToggle)(BOOL open);
/* Whether an install or a cleanup runs, which keeps its button off. */
@property BOOL installRunning, cleanupRunning;
/* Under the Server form's buttons: a symbol, a line, and Show Activity…
 * while an install or cleanup runs. */
@property NSTextField *errorLine;
@property NSTextField *connectionTitle, *connectionSubtitle, *connectionDetails;
@property NSBox *connectionPanel;
@property NSButton *testButton, *detailsButton;
@property NSBox *cleanupDivider;
/* The divider and the reason, shown together when cleanup is unavailable. */
@property NSStackView *cleanupWhy;
@property NSImageView *statusIcon;
@property NSButton *statusAction;
/* A settings error, such as a host that is not one, until an edit fixes
 * it; it comes first on that line. */
@property NSString *settingsError;
/* What the server last said, from Rust: {"state", "version", "detail"}. */
@property NSDictionary *serverState;
/* Under the cleanup panel's bullets, why it is unavailable. */
@property NSTextField *cleanupReason;
/* The activities Rust sent last, for the buttons they keep off. */
@property NSArray<NSDictionary *> *activities;
@property NSTimer *saveTimer;
@end

@implementation Settings
- (NSView *)server {
    self.host = textField(@"203.0.113.10 or vps.example.com", 260, self);
    self.user = textField(@"ubuntu", 140, self);
    self.port = textField(@"22", 70, self);
    self.key = textField(@"~/.ssh/id_ed25519", 260, self);
    NSTextField *keyNote = noteLabel();
    keyNote.stringValue = @"Leave empty to use your SSH agent and configuration.";
    // The rest of the SSH details, on request.
    NSButton *keyHelp = [[NSButton alloc] init];
    keyHelp.bezelStyle = NSBezelStyleHelpButton;
    keyHelp.title = @"";
    keyHelp.target = self;
    keyHelp.action = @selector(showKeyHelp:);
    keyHelp.toolTip = @"About SSH keys, host keys, and localhost";
    keyHelp.accessibilityLabel = @"SSH key help";
    self.installButton = pushButton(@"Install Runberth…", self, @selector(installRunberth:));
    self.testButton = pushButton(@"Test Connection", tray, @selector(testConnection:));
    self.statusIcon = [[NSImageView alloc] init];
    self.statusIcon.symbolConfiguration =
        [NSImageSymbolConfiguration configurationWithPointSize:26 weight:NSFontWeightSemibold];
    self.statusIcon.accessibilityElement = NO;
    self.connectionTitle = [NSTextField wrappingLabelWithString:@"Checking the server…"];
    self.connectionTitle.font = [NSFont systemFontOfSize:16 weight:NSFontWeightSemibold];
    self.connectionSubtitle = [NSTextField wrappingLabelWithString:@""];
    self.connectionSubtitle.textColor = NSColor.secondaryLabelColor;
    self.errorLine = [NSTextField wrappingLabelWithString:@""];
    self.connectionDetails = [NSTextField wrappingLabelWithString:@""];
    self.connectionDetails.font = [NSFont monospacedSystemFontOfSize:11 weight:NSFontWeightRegular];
    self.connectionDetails.selectable = YES;
    self.connectionDetails.hidden = YES;
    self.detailsButton = [NSButton checkboxWithTitle:@"Show Details" target:self action:@selector(toggleConnectionDetails:)];
    self.detailsButton.buttonType = NSButtonTypeOnOff;
    self.detailsButton.imagePosition = NSImageLeading;
    self.detailsButton.bordered = NO;
    // The two chevrons differ in height by a point: one height fits both,
    // so opening and closing the details never shifts the window.
    CGFloat chevronHeight = 0;
    for (NSString *name in @[ @"chevron.down", @"chevron.right" ]) {
        self.detailsButton.image = symbol(name, nil);
        chevronHeight = MAX(chevronHeight, ceil(self.detailsButton.fittingSize.height));
    }
    [self.detailsButton.heightAnchor constraintEqualToConstant:chevronHeight].active = YES;
    self.statusAction = [NSButton buttonWithTitle:@"Show Activity…" target:self action:@selector(openActivity:)];
    self.statusAction.bordered = NO;
    self.statusAction.contentTintColor = NSColor.linkColor;
    self.statusAction.hidden = YES;
    NSStackView *words = column(@[self.connectionTitle, self.connectionSubtitle, self.errorLine,
                                   self.detailsButton, self.connectionDetails, self.statusAction]);
    for (NSTextField *label in @[self.connectionTitle, self.connectionSubtitle, self.errorLine, self.connectionDetails]) {
        label.preferredMaxLayoutWidth = 320;
        [label.widthAnchor constraintEqualToConstant:320].active = YES;
    }
    // One above the other, the same width: the panel, and so the window,
    // stays narrow.
    NSStackView *actions = column(@[self.testButton, self.installButton]);
    actions.spacing = 8;
    [self.installButton.widthAnchor constraintEqualToAnchor:self.testButton.widthAnchor].active = YES;
    [actions setContentHuggingPriority:NSLayoutPriorityRequired forOrientation:NSLayoutConstraintOrientationHorizontal];
    NSView *actionSpacer = [[NSView alloc] init];
    [actionSpacer setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
    NSStackView *statusRow = row(@[self.statusIcon, words, actionSpacer, actions]);
    statusRow.alignment = NSLayoutAttributeTop;
    statusRow.spacing = 12;
    self.connectionPanel = [[NSBox alloc] init];
    self.connectionPanel.boxType = NSBoxCustom;
    self.connectionPanel.titlePosition = NSNoTitle;
    self.connectionPanel.borderWidth = 1;
    self.connectionPanel.cornerRadius = 10;
    self.connectionPanel.contentViewMargins = NSZeroSize;
    statusRow.translatesAutoresizingMaskIntoConstraints = NO;
    [self.connectionPanel.contentView addSubview:statusRow];
    [NSLayoutConstraint activateConstraints:@[
        [statusRow.topAnchor constraintEqualToAnchor:self.connectionPanel.contentView.topAnchor constant:16],
        [statusRow.bottomAnchor constraintEqualToAnchor:self.connectionPanel.contentView.bottomAnchor constant:-16],
        [statusRow.leadingAnchor constraintEqualToAnchor:self.connectionPanel.contentView.leadingAnchor constant:16],
        [statusRow.trailingAnchor constraintEqualToAnchor:self.connectionPanel.contentView.trailingAnchor constant:-16],
        [self.statusIcon.widthAnchor constraintEqualToConstant:28],
        [self.statusIcon.heightAnchor constraintEqualToConstant:28],
    ]];
    NSGridView *grid = form(@[
        @[ @"Host:", self.host ],
        @[ @"User:", self.user ],
        @[ @"Port:", self.port ],
        @[ @"SSH key:", column(@[ row(@[ self.key, pushButton(@"Choose…", self, @selector(chooseKey:)) ]),
                                  row(@[ keyNote, keyHelp ]) ]) ],
    ]);
    NSView *cleanup = [self cleanupSection];
    NSStackView *stack = column(@[ grid, self.connectionPanel, cleanup ]);
    stack.spacing = 16;
    // The form centred above the wider panels, as the other tabs centre
    // theirs.
    stack.alignment = NSLayoutAttributeCenterX;
    // A grid has no width of its own and would stretch to the panels', its
    // label column taking the slack: it takes the width its rows need.
    [grid.widthAnchor constraintEqualToConstant:ceil(grid.fittingSize.width)].active = YES;
    [NSLayoutConstraint activateConstraints:@[
        [self.connectionPanel.widthAnchor constraintEqualToAnchor:cleanup.widthAnchor],
        [self.connectionPanel.widthAnchor constraintEqualToConstant:560],
    ]];
    return stack;
}
/* Cleanup, which cannot be undone: a tinted red panel with a warning and
 * what it removes, beside a red button. The dialog it opens shows the
 * server's full plan. */
- (NSView *)cleanupSection {
    NSImageView *icon = [NSImageView
        imageViewWithImage:[NSImage imageWithSystemSymbolName:@"exclamationmark.circle.fill"
                                     accessibilityDescription:@"Warning"]];
    icon.symbolConfiguration = [NSImageSymbolConfiguration configurationWithPointSize:17
                                                                               weight:NSFontWeightSemibold];
    icon.contentTintColor = errorColor();
    NSTextField *warning = [NSTextField labelWithString:@"Remove Runberth from the server"];
    warning.font = [NSFont systemFontOfSize:NSFont.systemFontSize weight:NSFontWeightSemibold];
    NSStackView *heading = row(@[ icon, warning ]);
    heading.spacing = 10;
    NSMutableArray<NSView *> *lines = [NSMutableArray arrayWithObject:heading];
    for (NSString *removed in @[
             @"Removes every runner and its GitHub registration.",
             @"Deletes runner accounts and caches.",
             @"Removes the packages and swap Runberth added.",
             @"Can't be undone.",
         ]) {
        NSTextField *bullet = [NSTextField labelWithString:[@"•  " stringByAppendingString:removed]];
        bullet.font = [NSFont systemFontOfSize:12];
        bullet.textColor = NSColor.secondaryLabelColor;
        [lines addObject:bullet];
    }
    // Why Remove Runberth… is unavailable, when it is.
    self.cleanupReason = [NSTextField wrappingLabelWithString:@""];
    self.cleanupReason.font = [NSFont systemFontOfSize:12];
    self.cleanupReason.textColor = NSColor.secondaryLabelColor;
    self.cleanupReason.preferredMaxLayoutWidth = 300;
    self.cleanupDivider = [[NSBox alloc] init];
    self.cleanupDivider.boxType = NSBoxSeparator;
    // The line and the reason as one group with fixed widths, hidden as a
    // whole: hidden, it takes no room, and shown, neither collapses.
    NSStackView *why = column(@[ self.cleanupDivider, self.cleanupReason ]);
    why.spacing = 8;
    [NSLayoutConstraint activateConstraints:@[
        [self.cleanupReason.widthAnchor constraintEqualToConstant:300],
        [self.cleanupDivider.widthAnchor constraintEqualToConstant:300],
    ]];
    self.cleanupWhy = why;
    [lines addObject:why];
    NSStackView *text = column(lines);
    text.spacing = 5;
    [text setCustomSpacing:8 afterView:heading];
    // The bullets line up with the warning's text, past its icon.
    for (NSView *view in [lines subarrayWithRange:NSMakeRange(1, lines.count - 1)])
        [view.leadingAnchor constraintEqualToAnchor:warning.leadingAnchor].active = YES;

    // The same words as the sheet's button: the ellipsis says this one asks
    // first.
    CleanupButton *button = [CleanupButton buttonWithTitle:@"Clean Up…" target:self action:@selector(cleanup:)];
    button.label = @"Clean Up…";
    button.bezelStyle = NSBezelStyleRounded;
    self.cleanupButton = button;
    [self.cleanupButton setContentHuggingPriority:NSLayoutPriorityRequired
                                   forOrientation:NSLayoutConstraintOrientationHorizontal];
    NSView *spacer = [[NSView alloc] init];
    [spacer setContentHuggingPriority:NSLayoutPriorityDefaultLow
                       forOrientation:NSLayoutConstraintOrientationHorizontal];
    NSStackView *section = [NSStackView stackViewWithViews:@[ text, spacer, self.cleanupButton ]];
    section.alignment = NSLayoutAttributeTop;
    // The button level with the warning's line.
    [self.cleanupButton.centerYAnchor constraintEqualToAnchor:heading.centerYAnchor].active = YES;

    // A faint wash of the red, edged in it, in light and dark mode alike.
    NSBox *panel = [[NSBox alloc] init];
    panel.boxType = NSBoxCustom;
    panel.titlePosition = NSNoTitle;
    panel.borderWidth = 1;
    panel.cornerRadius = 10;
    panel.contentViewMargins = NSZeroSize;
    section.translatesAutoresizingMaskIntoConstraints = NO;
    [panel.contentView addSubview:section];
    [NSLayoutConstraint activateConstraints:@[
        [section.topAnchor constraintEqualToAnchor:panel.contentView.topAnchor constant:14],
        [section.bottomAnchor constraintEqualToAnchor:panel.contentView.bottomAnchor constant:-14],
        [section.leadingAnchor constraintEqualToAnchor:panel.contentView.leadingAnchor constant:14],
        [section.trailingAnchor constraintEqualToAnchor:panel.contentView.trailingAnchor constant:-14],
    ]];
    // Red while cleanup is available, grey while not.
    button.panel = panel;
    button.icon = icon;
    button.heading = warning;
    button.enabled = YES;
    self.cleanupWhy.hidden = YES;
    return panel;
}
/* Stands in for a stored token in the token field, which shows it as dots;
 * a GitHub token never contains "•", so typing or pasting replaces it. */
static NSString *const StoredTokenMask = @"••••••••••••••••••••";

- (NSView *)github {
    self.token = [[NSSecureTextField alloc] init];
    self.token.placeholderString = @"github_pat_… or ghp_…";
    self.token.delegate = self;
    [self.token.widthAnchor constraintEqualToConstant:244].active = YES;
    self.tokenState = statusLine(300);
    self.saveTokenButton = pushButton(@"Save", self, @selector(saveToken:));
    self.saveTokenButton.enabled = NO;
    self.removeTokenButton = pushButton(@"Remove Token", self, @selector(removeToken:));
    self.removeTokenButton.enabled = NO;
    NSTextField *tokenNote = noteLabel();
    tokenNote.stringValue = @"Needs Actions: Read for runs, plus Administration: Read and write and "
                            @"Contents: Read to connect repositories. Kept in your login keychain.";
    NSButton *learnMore = [NSButton buttonWithTitle:@"Learn More…" target:self action:@selector(openTokenHelp:)];
    learnMore.bordered = NO;
    learnMore.font = [NSFont systemFontOfSize:NSFont.smallSystemFontSize];
    learnMore.contentTintColor = NSColor.linkColor;
    // Which token the app uses, when the command overrides a stored one.
    self.tokenSource = noteLabel();
    self.tokenSource.hidden = YES;
    self.tokenCommand = textField(@"gh auth token --user NAME", 260, self);
    NSTextField *commandNote = noteLabel();
    commandNote.stringValue = @"Optional. When set, the app runs this command for the token instead of "
                              @"reading the keychain.";
    NSStackView *notes = column(@[ tokenNote, learnMore ]);
    notes.spacing = 0;
    return form(@[
        @[ @"Token:", column(@[ row(@[ self.token, self.saveTokenButton ]), self.tokenState, self.tokenSource,
                                notes ]) ],
        @[ @"", row(@[ pushButton(@"Create a Token…", self, @selector(createToken:)), self.removeTokenButton ]) ],
        NSNull.null,
        @[ @"Token command:", column(@[ self.tokenCommand, commandNote ]) ],
    ]);
}
- (NSView *)general {
    self.interval = textField(@"20", 60, self);
    self.notifications = [[NSPopUpButton alloc] init];
    for (NSArray *choice in @[ @[ @"Everything", @"all" ], @[ @"Failures and fixes", @"failures" ],
                               @[ @"Off", @"off" ] ]) {
        [self.notifications addItemWithTitle:choice[0]];
        self.notifications.lastItem.representedObject = choice[1];
    }
    self.notifications.target = self;
    self.notifications.action = @selector(changed:);
    self.loginBox = [NSButton checkboxWithTitle:@"Launch at Login" target:self action:@selector(toggleLogin:)];
    self.loginNote = statusLine(300);
    // Selectable, so the path can be copied.
    self.settingsPath = noteLabel();
    self.settingsPath.selectable = YES;
    self.settingsPath.lineBreakMode = NSLineBreakByTruncatingMiddle;
    self.settingsPath.maximumNumberOfLines = 1;
    NSButton *reveal = pushButton(@"Show in Finder", self, @selector(revealFile:));
    return form(@[
        @[ @"Refresh every:", row(@[ self.interval, [NSTextField labelWithString:@"seconds"] ]) ],
        @[ @"Notifications:", [self notificationPermission] ],
        @[ @"Startup:", column(@[ self.loginBox, self.loginNote ]) ],
        @[ @"Command line:", [self commandLineTool] ],
        NSNull.null,
        @[ @"Settings file:", column(@[ row(@[ pushButton(@"Open settings.json", self, @selector(openFile:)), reveal ]),
                                        self.settingsPath ]) ],
    ]);
}
- (id)updater {
    return [tray.updaterController valueForKey:@"updater"];
}
- (NSView *)updates {
    self.updatesBox = [NSButton checkboxWithTitle:@"Automatically check for updates"
                                           target:self
                                           action:@selector(changed:)];
    self.checkInterval = [[NSPopUpButton alloc] init];
    for (NSArray *choice in @[ @[ @"Daily", @86400 ], @[ @"Weekly", @604800 ], @[ @"Monthly", @2592000 ] ]) {
        [self.checkInterval addItemWithTitle:choice[0]];
        self.checkInterval.lastItem.tag = [choice[1] integerValue];
    }
    self.checkInterval.target = self;
    self.checkInterval.action = @selector(chooseInterval:);
    self.lastChecked = [NSTextField labelWithString:@""];
    self.checkNow = pushButton(@"Check Now…", self, @selector(checkNow:));
    self.version = [NSTextField labelWithString:@""];
    // This tab updates the app; the server has its own.
    NSTextField *serverNote = noteLabel();
    serverNote.stringValue = @"This app's version. Update Server… in the Server tab updates the server.";
    NSGridView *grid = form(@[
        @[ @"App updates:", self.updatesBox ],
        @[ @"", self.checkInterval ],
        @[ @"Last checked:", self.lastChecked ],
        @[ @"", self.checkNow ],
        NSNull.null,
        @[ @"Version:", column(@[ self.version, serverNote ]) ],
    ]);
    // Without Sparkle, the app checks daily and keeps no check history.
    self.sparkleRows = @[ [grid rowAtIndex:1], [grid rowAtIndex:2] ];
    return grid;
}
- (NSView *)support {
    // Ko-fi's logo from the app's asset catalog; a build without one shows a cup.
    NSImage *logo = [NSImage imageNamed:@"KoFi"];
    NSImageView *cup;
    if (logo) {
        cup = [NSImageView imageViewWithImage:logo];
        [cup.widthAnchor constraintEqualToAnchor:cup.heightAnchor multiplier:logo.size.width / logo.size.height]
            .active = YES;
    } else {
        NSImageSymbolConfiguration *large = [NSImageSymbolConfiguration configurationWithPointSize:34
                                                                                            weight:NSFontWeightRegular];
        cup = [NSImageView imageViewWithImage:[symbol(@"cup.and.saucer.fill", @"Ko-fi")
                                                  imageWithSymbolConfiguration:large]];
        cup.contentTintColor = NSColor.controlAccentColor;
    }
    cup.imageScaling = NSImageScaleProportionallyUpOrDown;
    // Both images get the same height, so the buttons below line up.
    [cup.heightAnchor constraintEqualToConstant:40].active = YES;
    // GitHub's mark from Primer Octicons (MIT), a template drawn in the text
    // colour; a build without it shows a star.
    NSImage *mark = [NSImage imageNamed:@"GitHub"] ?: symbol(@"star", nil);
    mark.accessibilityDescription = @"GitHub";
    NSImageView *github = [NSImageView imageViewWithImage:mark];
    github.contentTintColor = NSColor.labelColor;
    github.imageScaling = NSImageScaleProportionallyUpOrDown;
    [github.heightAnchor constraintEqualToConstant:40].active = YES;
    [github.widthAnchor constraintEqualToAnchor:github.heightAnchor].active = YES;
    NSButton *starButton = pushButton(@"Star on GitHub", self, @selector(openProject:));
    NSButton *coffeeButton = pushButton(@"Buy a Coffee", self, @selector(openDonate:));
    [starButton.widthAnchor constraintEqualToConstant:150].active = YES;
    [coffeeButton.widthAnchor constraintEqualToConstant:150].active = YES;
    NSStackView *(^option)(NSArray<NSView *> *) = ^NSStackView *(NSArray<NSView *> *views) {
      NSStackView *group = [NSStackView stackViewWithViews:views];
      group.orientation = NSUserInterfaceLayoutOrientationVertical;
      group.alignment = NSLayoutAttributeCenterX;
      group.spacing = 10;
      return group;
    };
    NSStackView *choices =
        [NSStackView stackViewWithViews:@[ option(@[ github, starButton ]), option(@[ cup, coffeeButton ]) ]];
    choices.orientation = NSUserInterfaceLayoutOrientationHorizontal;
    choices.alignment = NSLayoutAttributeTop;
    choices.distribution = NSStackViewDistributionFillEqually;
    choices.spacing = 24;
    NSTextField *free = [NSTextField wrappingLabelWithString:
        @"Runberth is free and open source. Every feature is available to everyone."];
    NSTextField *ask = [NSTextField wrappingLabelWithString:
        @"If you find it useful, star the project on GitHub or support its development with a coffee on Ko-fi."];
    free.preferredMaxLayoutWidth = ask.preferredMaxLayoutWidth = 400;
    // A problem goes to GitHub's bug report form, prefilled by the app.
    NSBox *line = [[NSBox alloc] init];
    line.boxType = NSBoxSeparator;
    NSTextField *problem = [NSTextField labelWithString:@"Need help?"];
    NSStackView *report = row(@[
        problem, pushButton(@"Documentation…", self, @selector(openDocumentation:)),
        pushButton(@"Report a Problem…", self, @selector(reportProblem:))
    ]);
    report.alignment = NSLayoutAttributeCenterY;
    NSStackView *stack = column(@[ free, ask, choices, line, report ]);
    stack.spacing = 16;
    [stack setCustomSpacing:26 afterView:ask];
    [stack setCustomSpacing:24 afterView:choices];
    [choices.widthAnchor constraintEqualToConstant:380].active = YES;
    [line.widthAnchor constraintEqualToConstant:400].active = YES;
    return stack;
}
- (void)openDocumentation:(id)sender {
    [NSWorkspace.sharedWorkspace
        openURL:[NSURL URLWithString:@"https://github.com/vantalter/runberth/blob/main/docs/desktop-app.md"]];
}
- (void)reportProblem:(id)sender {
    emit(@"report", @"");
}
- (void)openProject:(id)sender {
    [NSWorkspace.sharedWorkspace openURL:[NSURL URLWithString:ProjectURL]];
}
/* Sparkle's schedule and history, read again whenever the window shows. */
- (void)refreshUpdates {
    id updater = [self updater];
    for (NSGridRow *gridRow in self.sparkleRows)
        gridRow.hidden = !updater;
    if (!updater)
        return;
    [self.checkInterval selectItemWithTag:[[updater valueForKey:@"updateCheckInterval"] integerValue]];
    if (self.checkInterval.indexOfSelectedItem < 0)
        [self.checkInterval selectItemAtIndex:0];
    self.checkInterval.enabled = self.updatesBox.state == NSControlStateValueOn;
    NSDate *date = [updater valueForKey:@"lastUpdateCheckDate"];
    self.lastChecked.stringValue = date ? [NSDateFormatter localizedStringFromDate:date
                                                                         dateStyle:NSDateFormatterMediumStyle
                                                                         timeStyle:NSDateFormatterMediumStyle]
                                        : @"Never";
}
/* The permission macOS gives the app, beside a button to its page in
 * System Settings; both always take their space, so the window keeps its
 * size whatever the permission. */
/* The choice and the button to macOS's settings on one line, and whether
 * macOS allows notifications under them. */
- (NSView *)notificationPermission {
    self.notificationsStatus = statusLine(300);
    NSStackView *line = row(@[ self.notifications,
                               pushButton(@"Notification Settings…", self, @selector(openNotificationSettings:)) ]);
    line.alignment = NSLayoutAttributeCenterY;
    return column(@[ line, self.notificationsStatus ]);
}
- (void)refreshNotificationPermission {
    if (!tray.canNotify) {
        setStatus(self.notificationsStatus, @"Available in the Runberth app", YES);
        return;
    }
    [UNUserNotificationCenter.currentNotificationCenter
        getNotificationSettingsWithCompletionHandler:^(UNNotificationSettings *settings) {
          dispatch_async(dispatch_get_main_queue(), ^{
            switch (settings.authorizationStatus) {
            case UNAuthorizationStatusDenied:
                setStatus(self.notificationsStatus,
                          @"Off for Runberth in System Settings — notifications are not shown", NO);
                break;
            case UNAuthorizationStatusNotDetermined:
                setStatus(self.notificationsStatus, @"Not yet allowed", YES);
                break;
            default:
                setStatus(self.notificationsStatus, @"Allowed in System Settings", YES);
            }
          });
        }];
}
/* The `runberth` command: this app's binary, linked into /usr/local/bin. */
static NSString *const CommandLinePath = @"/usr/local/bin/runberth";

- (NSView *)commandLineTool {
    self.commandLineButton = pushButton(@"Install Command Line Tool…", self, @selector(toggleCommandLineTool:));
    self.commandLineStatus = statusLine(300);
    return column(@[ self.commandLineButton, self.commandLineStatus ]);
}
/* Whether there is a runberth command at /usr/local/bin, whatever put it
 * there: this app, another copy of it, or install.sh. */
- (BOOL)commandLineToolInstalled {
    // The link itself, so a link to an app that moved counts too.
    return [NSFileManager.defaultManager attributesOfItemAtPath:CommandLinePath error:NULL] != nil;
}
/* Where the installed command comes from. */
- (NSString *)commandLineSource {
    NSString *target = [NSFileManager.defaultManager destinationOfSymbolicLinkAtPath:CommandLinePath error:NULL];
    if (!target)
        return @"a separate copy";
    if ([target isEqualToString:NSBundle.mainBundle.executablePath])
        return @"linked to this app";
    NSString *inApp = @"/Contents/MacOS/runberth";
    NSString *app = [target hasSuffix:inApp] ? [target substringToIndex:target.length - inApp.length] : target;
    return [@"linked to " stringByAppendingString:app.stringByAbbreviatingWithTildeInPath];
}
- (void)refreshCommandLineTool {
    BOOL installed = [self commandLineToolInstalled];
    self.commandLineButton.title = installed ? @"Remove Command Line Tool…" : @"Install Command Line Tool…";
    if (installed)
    {
        NSString *source = [self commandLineSource];
        NSString *joiner = [source hasPrefix:@"linked"] ? @"Installed, " : @"Installed as ";
        setStatus(self.commandLineStatus, [joiner stringByAppendingString:source], YES);
    }
    else
        setStatus(self.commandLineStatus, @"Adds /usr/local/bin/runberth, linked to this app", YES);
}
/* The work under way, which keeps the Server tab's buttons off. */
- (void)showActivities:(NSArray<NSDictionary *> *)activities {
    self.activities = activities;
    BOOL installing = NO, cleaning = NO;
    for (NSDictionary *activity in activities) {
        if (![activity[@"running"] boolValue])
            continue;
        installing |= [activity[@"key"] isEqualToString:@"install"];
        cleaning |= [activity[@"key"] isEqualToString:@"cleanup"];
    }
    self.installRunning = installing;
    self.cleanupRunning = cleaning;
    [self refreshServer];
}
- (BOOL)serverStateMatchesFields {
    NSDictionary *connection = self.serverState[@"connection"];
    if (![connection isKindOfClass:NSDictionary.class])
        return NO;
    NSCharacterSet *space = NSCharacterSet.whitespaceAndNewlineCharacterSet;
    NSString *key = [connection[@"key"] isKindOfClass:NSString.class] ? connection[@"key"] : @"";
    NSString *port = [self.port.stringValue stringByTrimmingCharactersInSet:space];
    if (!port.length || [port rangeOfCharacterFromSet:[[NSCharacterSet characterSetWithCharactersInString:@"0123456789"] invertedSet]].location != NSNotFound)
        return NO;
    return [connection[@"host"] isEqualToString:[self.host.stringValue stringByTrimmingCharactersInSet:space]] &&
        [connection[@"user"] isEqualToString:[self.user.stringValue stringByTrimmingCharactersInSet:space]] &&
        [connection[@"port"] integerValue] == self.port.integerValue &&
        [key isEqualToString:[self.key.stringValue stringByTrimmingCharactersInSet:space]];
}
- (BOOL)serverHasRunberth {
    NSString *state = [self serverStateMatchesFields] ? self.serverState[@"state"] : nil;
    return [state isEqualToString:@"installed"] || [state isEqualToString:@"unavailable"];
}
- (void)showServerLine:(NSString *)text kind:(NSString *)kind symbol:(NSString *)symbol color:(NSColor *)color activity:(BOOL)activity {
    BOOL failed = [kind isEqualToString:@"unreachable"];
    BOOL installed = [kind isEqualToString:@"installed"];
    BOOL absent = [kind isEqualToString:@"absent"];
    BOOL unavailable = [kind isEqualToString:@"unavailable"];
    NSString *host = self.host.stringValue ?: @"";
    NSString *user = self.user.stringValue ?: @"";
    NSString *address = [NSString stringWithFormat:@"%@@%@", user, host];
    NSString *port = self.port.stringValue;
    if (port.length && ![port isEqualToString:@"22"])
        address = [address stringByAppendingFormat:@":%@", port];
    self.connectionTitle.stringValue = failed ? @"Couldn’t connect to the server"
        : installed ? @"Installed on the server" : absent ? @"Connected to the server"
        : unavailable ? @"Connected · Runberth status unavailable" : text;
    self.connectionSubtitle.stringValue = absent
        ? [@"Runberth is not installed yet · " stringByAppendingString:address]
        : installed && [self.serverState[@"version"] length]
            ? [NSString stringWithFormat:@"Runberth %@ · %@", self.serverState[@"version"], address] : address;
    self.errorLine.stringValue = failed || unavailable ? text : @"";
    self.errorLine.textColor = unavailable ? warningColor() : errorColor();
    self.errorLine.hidden = !failed && !unavailable;
    NSString *details = text;
    if (failed) {
        for (NSString *reason in @[@"Host key verification failed.", @"Permission denied", @"Connection refused",
                                   @"Connection timed out", @"Could not resolve hostname"]) {
            if ([text localizedCaseInsensitiveContainsString:reason]) {
                self.errorLine.stringValue = reason;
                break;
            }
        }
    }
    if (![self.connectionDetails.stringValue isEqualToString:details]) {
        self.detailsButton.state = NSControlStateValueOff;
    }
    self.connectionDetails.stringValue = details;
    self.detailsButton.hidden = !failed && !unavailable;
    self.connectionDetails.hidden = (!failed && !unavailable) || self.detailsButton.state != NSControlStateValueOn;
    self.detailsButton.image = [NSImage imageWithSystemSymbolName:self.connectionDetails.hidden ? @"chevron.right" : @"chevron.down"
                                       accessibilityDescription:nil];
    self.statusIcon.image = symbol ? [NSImage imageWithSystemSymbolName:symbol accessibilityDescription:nil] : nil;
    NSColor *tint = color ?: NSColor.secondaryLabelColor;
    self.statusIcon.contentTintColor = tint;
    self.connectionPanel.fillColor = [tint colorWithAlphaComponent:0.07];
    self.connectionPanel.borderColor = [tint colorWithAlphaComponent:0.3];
    self.statusAction.hidden = !activity;
    self.testButton.title = failed ? @"Test Again" : @"Test Connection";
}
- (void)toggleConnectionDetails:(NSButton *)sender {
    self.connectionDetails.hidden = sender.state != NSControlStateValueOn;
    sender.image = symbol(self.connectionDetails.hidden ? @"chevron.right" : @"chevron.down", nil);
    [self fitWindowToTab:YES];
}
/* The window fits the chosen tab's height. The Server tab, the widest,
 * has its own width; the others share the widest of theirs, the General
 * tab's on current macOS, so moving among them changes only the height. Called again when the Server tab's content
 * changes height, as its error details open or close. Animated, the window
 * grows or shrinks smoothly, keeping its top edge and its centre, so the
 * toolbar's tabs stay where they were. */
- (void)fitWindowToTab:(BOOL)animate {
    NSTabViewController *tabs = (NSTabViewController *)self.window.contentViewController;
    if (![tabs isKindOfClass:NSTabViewController.class] || tabs.tabViewItems.count == 0)
        return;
    NSInteger selected = MAX(tabs.selectedTabViewItemIndex, 0);
    NSSize fitting = fittingTab(tabs.tabViewItems[selected]);
    CGFloat width = fitting.width;
    if (selected > 0)
        for (NSTabViewItem *item in [tabs.tabViewItems subarrayWithRange:NSMakeRange(1, tabs.tabViewItems.count - 1)])
            width = MAX(width, fittingTab(item).width);
    // In steps of 4 points: a tab's text measures a point larger once it
    // has been on screen, which must not move the window.
    NSSize size = NSMakeSize(ceil(width / 4) * 4 + 60, ceil(fitting.height / 4) * 4 + 40);
    NSRect frame = self.window.frame;
    NSRect content = [self.window contentRectForFrameRect:frame];
    if (fabs(NSWidth(content) - size.width) < 0.5 && fabs(NSHeight(content) - size.height) < 0.5)
        return;
    content.size = size;
    NSRect fitted = [self.window frameRectForContentRect:content];
    fitted.origin.y = NSMaxY(frame) - NSHeight(fitted);
    fitted.origin.x = round(NSMidX(frame) - NSWidth(fitted) / 2);
    if (!animate || !self.window.visible || NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion) {
        [self.window setFrame:fitted display:YES animate:NO];
        return;
    }
    [NSAnimationContext runAnimationGroup:^(NSAnimationContext *context) {
      context.duration = 0.25;
      context.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseInEaseOut];
      [self.window.animator setFrame:fitted display:YES];
    }];
}
/* Render the explicit result for these connection fields. A settings error
 * or active operation takes precedence; test outcomes stay in Activity. */
- (void)refreshServer {
    BOOL current = [self serverStateMatchesFields];
    NSString *state = current ? self.serverState[@"state"] : self.host.stringValue.length ? @"checking" : @"none";
    NSString *detail = self.serverState[@"detail"] ?: @"";
    NSDictionary *running = nil;
    for (NSDictionary *activity in self.activities)
        if ([activity[@"running"] boolValue])
            running = activity;

    if (self.settingsError.length) {
        [self showServerLine:self.settingsError kind:@"settings-error"
                      symbol:@"exclamationmark.triangle.fill"
                       color:errorColor()
                    activity:NO];
    } else if (running) {
        NSString *key = running[@"key"];
        BOOL mutation = [key isEqualToString:@"install"] || [key isEqualToString:@"cleanup"];
        [self showServerLine:[NSString stringWithFormat:@"%@…", running[@"title"]] kind:@"working"
                      symbol:@"clock"
                       color:NSColor.secondaryLabelColor
                    activity:mutation];
    } else if ([state isEqualToString:@"installed"]) {
        [self showServerLine:[NSString stringWithFormat:@"Installed · Runberth %@", self.serverState[@"version"]] kind:@"installed"
                      symbol:@"checkmark.circle.fill"
                       color:successColor()
                    activity:NO];
    } else if ([state isEqualToString:@"absent"]) {
        [self showServerLine:@"Connected · Runberth is not installed" kind:@"absent"
                      symbol:@"info.circle.fill"
                       color:NSColor.controlAccentColor
                    activity:NO];
    } else if ([state isEqualToString:@"unavailable"]) {
        [self showServerLine:[@"Runberth status unavailable: " stringByAppendingString:detail] kind:@"unavailable"
                      symbol:@"exclamationmark.triangle.fill"
                       color:warningColor()
                    activity:NO];
    } else if ([state isEqualToString:@"unreachable"]) {
        [self showServerLine:[@"Unreachable: " stringByAppendingString:detail] kind:@"unreachable"
                      symbol:@"xmark.circle.fill"
                       color:errorColor()
                    activity:NO];
    } else if ([state isEqualToString:@"none"]) {
        [self showServerLine:@"Enter the server's host to connect." kind:@"none" symbol:nil color:nil activity:NO];
    } else {
        [self showServerLine:@"Checking the server…" kind:@"checking" symbol:nil color:nil activity:NO];
    }

    // Install on a server without Runberth; update one that has it, which
    // also fixes a missing sudoers rule or a server too old for the app.
    BOOL has = [self serverHasRunberth];
    self.installButton.title = has ? @"Update Server…" : @"Install Runberth…";
    // Updating has something to do only on a server older than this app, or
    // one whose status cannot be read, which an update repairs. One already
    // at this app's version has nothing to gain from reinstalling it.
    BOOL upToDate = [state isEqualToString:@"installed"] && ![self.serverState[@"outdated"] boolValue];
    self.installButton.enabled = !self.installRunning && !self.cleanupRunning &&
                                 ((has && !upToDate) || [state isEqualToString:@"absent"]);
    self.installButton.toolTip =
        upToDate ? [NSString stringWithFormat:@"Runberth %@ on the server matches this app; there is nothing to update",
                                             self.serverState[@"version"] ?: @""]
                : nil;

    NSString *reason = nil;
    if (self.cleanupRunning)
        reason = @"A cleanup is running.";
    else if (self.installRunning)
        reason = @"Available once the install or update ends.";
    else if ([state isEqualToString:@"absent"])
        reason = @"Runberth is not installed on this server yet.";
    else if ([state isEqualToString:@"unreachable"])
        reason = @"Available once the server answers.";
    else if (![self serverHasRunberth])
        reason = @"Available once the server's status is known.";
    self.cleanupButton.enabled = reason == nil;
    self.cleanupReason.stringValue = reason ?: @"";
    self.cleanupReason.hidden = reason == nil;
    self.cleanupWhy.hidden = reason == nil;
    BOOL busy = running != nil || changeRunning();
    self.testButton.enabled = !busy && self.host.stringValue.length > 0;
    self.installButton.enabled = self.installButton.enabled && !busy;
    self.installButton.hidden = !has && ![state isEqualToString:@"absent"];
    self.installButton.bezelColor = [state isEqualToString:@"absent"] ? NSColor.controlAccentColor : nil;
    [self fitWindowToTab:YES];
}
- (void)openActivity:(id)sender {
    [activityWindow() showActivity:nil];
}
/* The SSH details that do not fit under the field. */
- (void)showKeyHelp:(NSButton *)sender {
    NSTextField *text = [NSTextField
        wrappingLabelWithString:@"Without a key, ssh uses your agent and ~/.ssh/config.\n\n"
                                @"The server's host key must already be known: connect once with ssh first, "
                                @"and check its fingerprint.\n\n"
                                @"On Linux, localhost on port 22 runs Runberth on this computer, without SSH; "
                                @"another port, as a virtual machine's, still uses SSH."];
    text.font = [NSFont systemFontOfSize:NSFont.smallSystemFontSize];
    text.preferredMaxLayoutWidth = 280;
    NSViewController *controller = [[NSViewController alloc] init];
    NSView *view = [[NSView alloc] init];
    text.translatesAutoresizingMaskIntoConstraints = NO;
    [view addSubview:text];
    [NSLayoutConstraint activateConstraints:@[
        [text.topAnchor constraintEqualToAnchor:view.topAnchor constant:12],
        [text.bottomAnchor constraintEqualToAnchor:view.bottomAnchor constant:-12],
        [text.leadingAnchor constraintEqualToAnchor:view.leadingAnchor constant:12],
        [text.trailingAnchor constraintEqualToAnchor:view.trailingAnchor constant:-12],
        [text.widthAnchor constraintEqualToConstant:280],
    ]];
    controller.view = view;
    NSPopover *popover = [[NSPopover alloc] init];
    popover.behavior = NSPopoverBehaviorTransient;
    popover.contentViewController = controller;
    [popover showRelativeToRect:sender.bounds ofView:sender preferredEdge:NSRectEdgeMaxY];
}
/* What the command line button did, for the menu and the Activity window, as
 * every other activity. */
static void recordCommandLine(NSString *title, BOOL ok, NSString *result) {
    NSDictionary *done = @{@"key" : @"command-line", @"title" : title, @"ok" : @(ok), @"result" : result};
    NSData *json = [NSJSONSerialization dataWithJSONObject:done options:0 error:NULL];
    emit(@"activity-record", [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding]);
}
/* Runs a shell command as an administrator, after macOS asks for the password;
 * NO if it failed or was cancelled, with the failure shown. */
- (BOOL)runAsAdministrator:(NSString *)command {
    NSString *escaped = [[command stringByReplacingOccurrencesOfString:@"\\" withString:@"\\\\"]
        stringByReplacingOccurrencesOfString:@"\"" withString:@"\\\""];
    NSString *source = [NSString stringWithFormat:@"do shell script \"%@\" with administrator privileges", escaped];
    NSDictionary *failure = nil;
    [[[NSAppleScript alloc] initWithSource:source] executeAndReturnError:&failure];
    // Cancelling the password prompt is not an error worth showing.
    if (failure && [failure[NSAppleScriptErrorNumber] integerValue] != -128)
        recordCommandLine(@"Changing the runberth command", NO,
                          [@"Couldn't change the runberth command: "
                              stringByAppendingString:failure[NSAppleScriptErrorMessage] ?: @"the command failed"]);
    return failure == nil;
}
/* A path in single quotes for the shell. */
static NSString *shellQuoted(NSString *path) {
    return [NSString stringWithFormat:@"'%@'", [path stringByReplacingOccurrencesOfString:@"'" withString:@"'\\''"]];
}
- (void)toggleCommandLineTool:(id)sender {
    if ([self commandLineToolInstalled])
        [self removeCommandLineTool];
    else
        [self installCommandLineTool];
}
- (void)installCommandLineTool {
    NSString *executable = NSBundle.mainBundle.executablePath;
    NSFileManager *files = NSFileManager.defaultManager;
    NSDictionary *existing = [files attributesOfItemAtPath:CommandLinePath error:NULL];
    BOOL replaceable = !existing || [existing[NSFileType] isEqualToString:NSFileTypeSymbolicLink];
    if ([files isWritableFileAtPath:@"/usr/local/bin"] && replaceable) {
        NSError *error = nil;
        [files removeItemAtPath:CommandLinePath error:NULL];
        if (![files createSymbolicLinkAtPath:CommandLinePath withDestinationPath:executable error:&error]) {
            recordCommandLine(@"Installing the runberth command", NO,
                              [@"Couldn't install the runberth command: "
                                  stringByAppendingString:error.localizedDescription]);
            return;
        }
    } else if (![self runAsAdministrator:[NSString stringWithFormat:@"mkdir -p /usr/local/bin && ln -sf %@ %@",
                                                                     shellQuoted(executable),
                                                                     shellQuoted(CommandLinePath)]]) {
        return;
    }
    recordCommandLine(@"Installing the runberth command", YES,
                      @"Installed the runberth command: run runberth in Terminal");
    [self refreshCommandLineTool];
}
/* Removes the runberth command at /usr/local/bin, whatever installed it. */
- (void)removeCommandLineTool {
    NSAlert *alert = [[NSAlert alloc] init];
    alert.messageText = @"Remove the runberth command?";
    alert.informativeText = [NSString
        stringWithFormat:@"This removes /usr/local/bin/runberth, %@. The app keeps working, and you can install "
                         @"the command again here at any time.",
                         [self commandLineSource]];
    [alert addButtonWithTitle:@"Remove"];
    [alert addButtonWithTitle:@"Cancel"];
    [alert beginSheetModalForWindow:self.window
                  completionHandler:^(NSModalResponse response) {
                    if (response != NSAlertFirstButtonReturn || ![self commandLineToolInstalled])
                        return;
                    NSError *error = nil;
                    if ([NSFileManager.defaultManager isWritableFileAtPath:@"/usr/local/bin"]) {
                        if (![NSFileManager.defaultManager removeItemAtPath:CommandLinePath error:&error]) {
                            recordCommandLine(@"Removing the runberth command", NO,
                                              [@"Couldn't remove the runberth command: "
                                                  stringByAppendingString:error.localizedDescription]);
                            return;
                        }
                    } else if (![self runAsAdministrator:[@"rm -f " stringByAppendingString:shellQuoted(CommandLinePath)]]) {
                        return;
                    }
                    recordCommandLine(@"Removing the runberth command", YES, @"Removed the runberth command");
                    [self refreshCommandLineTool];
                  }];
}
- (void)openNotificationSettings:(id)sender {
    NSString *page = [@"x-apple.systempreferences:com.apple.Notifications-Settings.extension?id="
        stringByAppendingString:NSBundle.mainBundle.bundleIdentifier ?: @""];
    if (![NSWorkspace.sharedWorkspace openURL:[NSURL URLWithString:page]])
        [NSWorkspace.sharedWorkspace
            openURL:[NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.notifications"]];
}
- (void)windowDidBecomeKey:(NSNotification *)notification {
    // The keychain or GitHub may have changed while the window was away.
    emit(@"token-check", @"");
    [self refreshNotificationPermission];
    [self refreshCommandLineTool];
    [self refreshUpdates];
}
- (void)chooseInterval:(NSPopUpButton *)sender {
    [[self updater] setValue:@((double)sender.selectedTag) forKey:@"updateCheckInterval"];
}
- (void)openDonate:(id)sender {
    [NSWorkspace.sharedWorkspace openURL:[NSURL URLWithString:DonateURL]];
}
- (void)build {
    SettingsTabs *tabs = [[SettingsTabs alloc] init];
    tabs.tabStyle = NSTabViewControllerTabStyleToolbar;
    [tabs addTabViewItem:pane(@"Server", symbol(@"server.rack", @"Server"), [self server])];
    [tabs addTabViewItem:pane(@"GitHub", symbol(@"key", @"GitHub"), [self github])];
    [tabs addTabViewItem:pane(@"General", symbol(@"gearshape", @"General"), [self general])];
    [tabs addTabViewItem:pane(@"Updates", symbol(@"arrow.triangle.2.circlepath", @"Updates"), [self updates])];
    [tabs addTabViewItem:pane(@"Support", symbol(@"heart", @"Support"), [self support])];
    __weak Settings *weakSelf = self;
    tabs.selected = ^{
      [weakSelf fitWindowToTab:YES];
    };
    self.window = [NSWindow windowWithContentViewController:tabs];
    self.window.styleMask = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable;
    [self fitWindowToTab:NO];
    self.window.releasedWhenClosed = NO;
    self.window.delegate = self;
    // Tab follows the reading order, as controls appear and hide.
    self.window.autorecalculatesKeyViewLoop = YES;
    [self.window center];
}
- (void)show:(NSDictionary *)state {
    if (!self.window)
        [self build];
    // An open window keeps what is being typed; a closed one shows the file.
    if (!self.window.visible) {
        NSDictionary *fields = state[@"fields"];
        self.host.stringValue = fields[@"host"] ?: @"";
        self.user.stringValue = fields[@"user"] ?: @"";
        self.port.stringValue = fields[@"port"] ?: @"";
        self.key.stringValue = fields[@"key"] ?: @"";
        self.tokenCommand.stringValue = fields[@"token_command"] ?: @"";
        self.interval.stringValue = fields[@"interval"] ?: @"";
        for (NSMenuItem *item in self.notifications.itemArray)
            if ([item.representedObject isEqual:fields[@"notifications"]])
                [self.notifications selectItem:item];
        self.updatesBox.state = [fields[@"check_updates"] boolValue] ? NSControlStateValueOn : NSControlStateValueOff;
        setStatus(self.tokenState, @"Checking the token…", YES);
        self.version.stringValue = [NSString stringWithFormat:@"%@", state[@"version"]];
        // With the home folder as ~, as people write it.
        self.settingsPath.stringValue = [state[@"path"] ?: @"" stringByAbbreviatingWithTildeInPath];
        self.settingsPath.toolTip = state[@"path"];
    }
    [self refreshNotificationPermission];
    [self refreshCommandLineTool];
    [self refreshUpdates];
    [self status:state];
    emit(@"token-check", @"");
    [NSApp activateIgnoringOtherApps:YES];
    [self.window makeKeyAndOrderFront:nil];
    // Since macOS 14 an app cannot always activate itself; show the window anyway.
    [self.window orderFrontRegardless];
    // Text lays out to its final height only once the window shows: measure
    // again then, so the window does not move by a point later.
    dispatch_async(dispatch_get_main_queue(), ^{
      [self fitWindowToTab:NO];
    });
    // No field is selected on opening, so a glance cannot overwrite the
    // host; Tab moves to it.
    [self.window makeFirstResponder:nil];
}
/* Updates the status lines that the dictionary names. */
/* Why Clean Up… could not show a plan, as a sheet on the window where it
 * was clicked, rather than only in the menu. */
- (void)explainCleanupError:(NSString *)error {
    if (!self.window.visible || self.window.attachedSheet)
        return;
    NSAlert *alert = [[NSAlert alloc] init];
    alert.messageText = @"Couldn't read the cleanup plan";
    alert.informativeText = error;
    [alert addButtonWithTitle:@"OK"];
    [alert beginSheetModalForWindow:self.window
                  completionHandler:^(NSModalResponse response) {
                    (void)response;
                    [self refreshServer];
                  }];
}
- (void)cleanup:(id)sender {
    // Clean up the server the window shows, not an edit still being typed.
    [self save];
    self.cleanupButton.enabled = NO;
    emit(@"cleanup-preview", @"");
}
/* Shows the server's dry-run plan and removes everything only on a second,
 * explicit choice: cleanup cannot be undone. */
/* Asks to confirm the server's cleanup plan: which server, what it removes
 * grouped, and the server's exact text on request. `changed` when the plan
 * differs from one confirmed before, which then removed nothing. */
- (void)confirmCleanup:(NSDictionary *)state {
    NSImageView *icon = [NSImageView
        imageViewWithImage:[NSImage imageWithSystemSymbolName:@"exclamationmark.circle.fill"
                                     accessibilityDescription:@"Warning"]];
    icon.symbolConfiguration = [NSImageSymbolConfiguration configurationWithPointSize:28
                                                                               weight:NSFontWeightSemibold];
    icon.contentTintColor = errorColor();
    NSTextField *title = [NSTextField labelWithString:@"Remove Runberth from the server?"];
    title.font = [NSFont systemFontOfSize:17 weight:NSFontWeightSemibold];
    NSTextField *target = [NSTextField labelWithString:state[@"cleanup_target"] ?: @""];
    target.font = [NSFont systemFontOfSize:13];
    target.textColor = NSColor.secondaryLabelColor;
    NSStackView *titles = column(@[ title, target ]);
    titles.spacing = 2;
    NSStackView *heading = row(@[ icon, titles ]);
    heading.spacing = 12;
    heading.alignment = NSLayoutAttributeCenterY;

    NSTextField *message = [NSTextField
        wrappingLabelWithString:@"This removes the Runberth-managed resources listed below, including GitHub runner "
                                @"registrations. This can't be undone. Update affected workflows' runs-on before "
                                @"removing their runners."];
    message.font = [NSFont systemFontOfSize:13];
    message.preferredMaxLayoutWidth = 460;
    NSMutableArray<NSView *> *parts = [NSMutableArray arrayWithObjects:heading, message, nil];
    if ([state[@"cleanup_changed"] boolValue]) {
        NSTextField *changed = [NSTextField
            wrappingLabelWithString:@"The plan changed since you reviewed it, so nothing was removed. Review it again."];
        changed.font = [NSFont systemFontOfSize:13 weight:NSFontWeightMedium];
        changed.textColor = warningColor();
        changed.preferredMaxLayoutWidth = 460;
        [parts addObject:changed];
    }

    NSScrollView *summary = readingView(170);
    NSTextView *summaryText = summary.documentView;
    NSArray *groups = [state[@"cleanup_groups"] isKindOfClass:NSArray.class] ? state[@"cleanup_groups"] : @[];
    [summaryText.textStorage setAttributedString:planSummary(groups)];
    [parts addObject:summary];

    // The server's own words, as `runberth cleanup` prints them.
    NSScrollView *raw = readingView(120);
    NSTextView *rawText = raw.documentView;
    rawText.font = [NSFont monospacedSystemFontOfSize:11 weight:NSFontWeightRegular];
    rawText.string = state[@"cleanup_plan"] ?: @"";
    raw.hidden = YES;
    NSButton *disclosure = [[NSButton alloc] init];
    disclosure.bezelStyle = NSBezelStyleDisclosure;
    [disclosure setButtonType:NSButtonTypePushOnPushOff];
    disclosure.title = @"";
    disclosure.accessibilityLabel = @"Show raw plan";
    NSButton *rawTitle = [NSButton buttonWithTitle:@"Show Raw Plan" target:nil action:nil];
    rawTitle.bordered = NO;
    rawTitle.font = [NSFont systemFontOfSize:12];
    NSStackView *rawRow = row(@[ disclosure, rawTitle ]);
    rawRow.spacing = 4;
    [parts addObjectsFromArray:@[ rawRow, raw ]];

    // Side by side at the right: Cancel, which Return and Escape choose,
    // and Remove Runberth, a destructive button only a click chooses.
    NSButton *cancel = pushButton(@"Cancel", self, @selector(endCleanupSheet:));
    cancel.tag = NSModalResponseCancel;
    cancel.keyEquivalent = @"\r";
    // Red, as the panel's button that opened it.
    CleanupButton *remove = [CleanupButton buttonWithTitle:@"Remove Runberth"
                                                    target:self
                                                    action:@selector(endCleanupSheet:)];
    remove.bezelStyle = NSBezelStyleRounded;
    remove.label = @"Remove Runberth";
    remove.tag = NSModalResponseOK;
    remove.enabled = YES;
    NSView *gap = [[NSView alloc] init];
    [gap setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
    NSStackView *buttons = row(@[ gap, remove, cancel ]);
    buttons.spacing = 10;
    [buttons.widthAnchor constraintEqualToConstant:460].active = YES;
    [parts addObject:buttons];

    NSStackView *content = column(parts);
    content.spacing = 12;
    [content setCustomSpacing:4 afterView:rawRow];
    [content setCustomSpacing:20 afterView:raw];
    [content setCustomSpacing:20 afterView:summary];
    content.edgeInsets = NSEdgeInsetsMake(20, 20, 20, 20);
    [message.widthAnchor constraintEqualToConstant:460].active = YES;

    CleanupSheet *sheet = [[CleanupSheet alloc] initWithContentRect:NSZeroRect
                                                          styleMask:NSWindowStyleMaskTitled
                                                            backing:NSBackingStoreBuffered
                                                              defer:NO];
    sheet.contentView = content;
    sheet.autorecalculatesKeyViewLoop = YES;
    [sheet setContentSize:content.fittingSize];
    // The disclosure and its words show the raw plan; the sheet grows.
    __weak NSWindow *weakSheet = sheet;
    void (^toggle)(BOOL) = ^(BOOL open) {
      disclosure.state = open ? NSControlStateValueOn : NSControlStateValueOff;
      raw.hidden = !open;
      [content setCustomSpacing:open ? 4 : 20 afterView:rawRow];
      [content layoutSubtreeIfNeeded];
      [weakSheet setContentSize:content.fittingSize];
    };
    self.rawPlanToggle = toggle;
    disclosure.target = self;
    disclosure.action = @selector(toggleRawPlan:);
    rawTitle.target = self;
    rawTitle.action = @selector(toggleRawPlan:);
    self.rawPlanDisclosure = disclosure;
    [content setCustomSpacing:20 afterView:rawRow];

    [self.window beginSheet:sheet
          completionHandler:^(NSModalResponse response) {
            self.rawPlanToggle = nil;
            self.rawPlanDisclosure = nil;
            if (response == NSModalResponseOK) {
                self.cleanupButton.enabled = NO;
                emit(@"cleanup-execute", @"");
                // Confirmed: the work shows at once, not after its first line.
                [activityWindow() showActivity:nil];
            } else {
                [self refreshServer];
            }
          }];
    // Cancel is the default button, drawn in the accent colour as macOS
    // draws one: Return chooses it. Not focused as well, which would draw a
    // focus ring in place of the colour.
    sheet.defaultButtonCell = cancel.cell;
}
- (void)toggleRawPlan:(NSButton *)sender {
    BOOL open = sender == self.rawPlanDisclosure ? sender.state == NSControlStateValueOn
                                                  : self.rawPlanDisclosure.state != NSControlStateValueOn;
    if (self.rawPlanToggle)
        self.rawPlanToggle(open);
}
- (void)endCleanupSheet:(NSButton *)sender {
    [self.window endSheet:sender.window returnCode:sender.tag];
}
/* The options for `runberth install`, which the app then runs, showing its
 * steps under Test Connection; when sudo on the server asks for a password,
 * it continues in Terminal. */
- (void)installRunberth:(id)sender {
    if (self.window.attachedSheet)
        return;
    // Install the server the window shows, not an edit still being typed.
    [self save];
    // Installed, or unreadable because too old or without its sudoers rule:
    // Update Server… reinstalls this version, with no options to ask.
    if ([self serverHasRunberth]) {
        self.installButton.enabled = NO;
        emit(@"update-server", [self formJSON]);
        [activityWindow() showActivity:nil];
        return;
    }
    NSAlert *alert = [[NSAlert alloc] init];
    alert.messageText = @"Install Runberth on the server";
    alert.informativeText =
        @"This installs Runberth for this app's version, the sudoers rule the app needs, and a host config "
        @"for your GitHub token's account with the runner label runberth-ci. If sudo on the server asks for a "
        @"password, the install continues in Terminal.";
    self.installSwap = [[NSPopUpButton alloc] init];
    for (NSArray *choice in @[ @[ @"No swap", @0 ], @[ @"2 GB", @2 ], @[ @"3 GB", @3 ], @[ @"4 GB", @4 ] ]) {
        [self.installSwap addItemWithTitle:choice[0]];
        self.installSwap.lastItem.tag = [choice[1] integerValue];
    }
    [self.installSwap selectItemWithTag:3];
    self.installOnDemand = [NSButton checkboxWithTitle:@"Start runners only when a job arrives (experimental)"
                                                target:nil
                                                action:nil];
    self.installOnDemand.state = NSControlStateValueOn;
    NSTextField *swapNote = noteLabel();
    swapNote.stringValue = @"Room for builds on a small server.";
    NSTextField *onDemandNote = noteLabel();
    onDemandNote.stringValue = @"Saves about 70 MB per repository; a job waits a few seconds for its runner.";
    // Build packages come from each repository's .github/runberth.json when
    // it connects; the install itself adds only what every runner needs.
    NSTextField *packagesNote = noteLabel();
    packagesNote.stringValue = @"Installs git, curl, unzip, and ca-certificates. Each repository lists the "
                               @"apt packages its builds need in .github/runberth.json.";
    NSGridView *options = form(@[
        @[ @"Swap:", column(@[ self.installSwap, swapNote ]) ],
        @[ @"Runners:", column(@[ self.installOnDemand, onDemandNote ]) ],
        @[ @"Packages:", packagesNote ],
    ]);
    options.frame = NSMakeRect(0, 0, options.fittingSize.width, options.fittingSize.height);
    alert.accessoryView = options;
    [alert addButtonWithTitle:@"Install"];
    NSButton *cancel = [alert addButtonWithTitle:@"Cancel"];
    cancel.keyEquivalent = @"\033";
    [alert beginSheetModalForWindow:self.window
                  completionHandler:^(NSModalResponse response) {
                    if (response != NSAlertFirstButtonReturn)
                        return;
                    NSDictionary *choice = @{
                        @"swap" : @(self.installSwap.selectedTag),
                        @"on_demand" : @(self.installOnDemand.state == NSControlStateValueOn),
                        @"connection" : [self formJSON],
                    };
                    NSData *json = [NSJSONSerialization dataWithJSONObject:choice options:0 error:NULL];
                    self.installButton.enabled = NO;
                    emit(@"install-server", [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding]);
                    [activityWindow() showActivity:nil];
                  }];
}
- (void)status:(NSDictionary *)state {
    if (state[@"error"]) {
        self.settingsError = state[@"error"];
        [self refreshServer];
    }
    if ([state[@"server_state"] isKindOfClass:NSDictionary.class]) {
        self.serverState = state[@"server_state"];
        [self refreshServer];
    }
    if (state[@"cleanup_plan"])
        [self confirmCleanup:state];
    if (state[@"cleanup_error"])
        [self explainCleanupError:state[@"cleanup_error"]];
    if (state[@"activities"])
        [self showActivities:state[@"activities"]];
    if (state[@"token_stored"]) {
        if (self.savingToken && [state[@"token_stored"] boolValue] && [state[@"token_ok"] boolValue])
            self.token.stringValue = @"";
        self.savingToken = NO;
        [self showStoredToken:[state[@"token_stored"] boolValue]];
    }
    if (state[@"token_state"]) {
        setStatus(self.tokenState, state[@"token_state"], [state[@"token_ok"] boolValue]);
        // A token that expires within the week still works: amber, not red.
        if ([state[@"token_warning"] boolValue])
            self.tokenState.textColor = warningColor();
    }
    if (state[@"login"]) {
        int login = [state[@"login"] intValue];
        self.loginBox.enabled = login >= 0;
        self.loginBox.state = login == 1 || login == 2 ? NSControlStateValueOn : NSControlStateValueOff;
        setStatus(self.loginNote,
                  login < 0   ? @"Available in the Runberth app on macOS 13 or later."
                  : login == 2 ? @"Approve Runberth in System Settings > General > Login Items."
                               : @"",
                  YES);
        // Nothing to say takes no room.
        self.loginNote.hidden = login == 0 || login == 1;
    }
}
- (NSString *)formJSON {
    NSDictionary *form = @{
        @"host" : self.host.stringValue,
        @"user" : self.user.stringValue,
        @"port" : self.port.stringValue,
        @"key" : self.key.stringValue,
        @"token_command" : self.tokenCommand.stringValue,
        @"interval" : self.interval.stringValue,
        @"notifications" : self.notifications.selectedItem.representedObject ?: @"all",
        @"check_updates" : @(self.updatesBox.state == NSControlStateValueOn),
    };
    NSData *json = [NSJSONSerialization dataWithJSONObject:form options:0 error:NULL];
    return [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding];
}
- (void)save {
    [self.saveTimer invalidate];
    self.saveTimer = nil;
    emit(@"settings-change", [self formJSON]);
}
- (void)controlTextDidChange:(NSNotification *)notification {
    if (notification.object == self.token) {
        // Typing over the stored token's dots starts a new token.
        NSString *typed = [self.token.stringValue stringByReplacingOccurrencesOfString:@"•" withString:@""];
        if (![typed isEqualToString:self.token.stringValue]) {
            NSText *editor = self.token.currentEditor;
            if (editor)
                editor.string = typed;
            else
                self.token.stringValue = typed;
        }
        self.saveTokenButton.enabled = typed.length > 0;
        return;
    }
    if (notification.object == self.host || notification.object == self.user ||
        notification.object == self.port || notification.object == self.key) {
        self.serverState = nil;
        [self refreshServer];
    }
    if (notification.object == self.tokenCommand)
        [self showTokenSource];
    [self.saveTimer invalidate];
    self.saveTimer = [NSTimer scheduledTimerWithTimeInterval:0.6
                                                     repeats:NO
                                                       block:^(NSTimer *__unused timer) {
                                                         (void)timer;
                                                         [self save];
                                                       }];
}
- (void)changed:(id)sender {
    [self save];
    self.checkInterval.enabled = self.updatesBox.state == NSControlStateValueOn;
}
- (void)windowWillClose:(NSNotification *)notification {
    if (self.saveTimer)
        [self save];
    emit(@"settings-closed", @"");
}
- (void)chooseKey:(id)sender {
    NSOpenPanel *panel = [NSOpenPanel openPanel];
    panel.showsHiddenFiles = YES;
    panel.message = @"Choose the private key for the server";
    panel.directoryURL = [NSURL fileURLWithPath:[@"~/.ssh" stringByExpandingTildeInPath] isDirectory:YES];
    [panel beginSheetModalForWindow:self.window
                  completionHandler:^(NSModalResponse response) {
                    if (response != NSModalResponseOK)
                        return;
                    self.key.stringValue = [panel.URL.path stringByAbbreviatingWithTildeInPath];
                    self.serverState = nil;
                    [self refreshServer];
                    [self save];
                  }];
}
- (void)saveToken:(id)sender {
    NSString *token = self.token.stringValue;
    if (!token.length || [token containsString:@"•"])
        return;
    self.saveTokenButton.enabled = NO;
    self.savingToken = YES;
    setStatus(self.tokenState, @"Saving and checking the token…", YES);
    emit(@"token-save", token);
}
/* Dots in the token field while a token is stored, unless a new one is
 * being typed, and Remove only when there is something to remove. The dots
 * are a fixed mask, never the token, which is not read back to show. */
- (void)showStoredToken:(BOOL)stored {
    NSString *value = self.token.stringValue;
    BOOL typing = value.length && ![value isEqualToString:StoredTokenMask];
    if (!typing) {
        if (self.token.currentEditor)
            [self.window makeFirstResponder:nil];
        self.token.stringValue = stored ? StoredTokenMask : @"";
    }
    self.token.placeholderString = @"github_pat_… or ghp_…";
    self.token.toolTip = stored ? @"Paste a new token and choose Save to replace the stored one" : nil;
    self.saveTokenButton.enabled = typing;
    self.removeTokenButton.enabled = stored;
    self.tokenStored = stored;
    [self showTokenSource];
}
/* Leaving the field empty keeps the stored token, so its dots come back. */
- (void)controlTextDidEndEditing:(NSNotification *)notification {
    if (notification.object == self.token && !self.token.stringValue.length && self.removeTokenButton.enabled)
        self.token.stringValue = StoredTokenMask;
}
/* A token command overrides the stored token: say so, so removing or
 * replacing the stored one is not mistaken for changing the one in use. */
- (void)showTokenSource {
    BOOL command = [self.tokenCommand.stringValue
                       stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet]
                       .length > 0;
    self.tokenSource.stringValue = @"The token command below is in use; the stored token is not.";
    self.tokenSource.hidden = !(command && self.tokenStored);
}
- (void)openTokenHelp:(id)sender {
    [NSWorkspace.sharedWorkspace
        openURL:[NSURL URLWithString:@"https://github.com/vantalter/runberth/blob/main/docs/desktop-app.md#requirements"]];
}
/* Asks first: monitoring and repository actions stop without a token. */
- (void)removeToken:(id)sender {
    NSAlert *alert = [[NSAlert alloc] init];
    alert.messageText = @"Remove the stored GitHub token?";
    alert.informativeText = @"Runberth stops showing runs and can't connect or disconnect repositories until "
                            @"you store a token again. This doesn't revoke the token on GitHub or remove any "
                            @"runner.";
    NSButton *remove = [alert addButtonWithTitle:@"Remove Token"];
    remove.hasDestructiveAction = YES;
    remove.keyEquivalent = @"";
    NSButton *cancel = [alert addButtonWithTitle:@"Cancel"];
    cancel.keyEquivalent = @"\r";
    [alert beginSheetModalForWindow:self.window
                  completionHandler:^(NSModalResponse response) {
                    if (response != NSAlertFirstButtonReturn)
                        return;
                    self.removeTokenButton.enabled = NO;
                    emit(@"token-remove", @"");
                  }];
}
- (void)createToken:(id)sender {
    [NSWorkspace.sharedWorkspace
        openURL:[NSURL URLWithString:@"https://github.com/settings/personal-access-tokens/new"]];
}
- (void)toggleLogin:(id)sender {
    emit(@"login-toggle", @"");
}
- (void)checkNow:(id)sender {
    emit(@"check-updates", @"");
}
- (void)openFile:(id)sender {
    [self save];
    emit(@"settings-file", @"");
}
- (void)revealFile:(id)sender {
    NSString *path = self.settingsPath.toolTip;
    if (path.length)
        [NSWorkspace.sharedWorkspace activateFileViewerSelectingURLs:@[ [NSURL fileURLWithPath:path] ]];
}
@end

@implementation Tray
- (void)testConnection:(id)sender {
    // Test what the window shows, not an edit still waiting to be saved.
    [settings save];
    // A short read: its result shows under the button, not in a window.
    emit(@"settings-test", @"");
}
- (void)installSignalHandlers {
    signal(SIGTERM, SIG_IGN);
    signal(SIGINT, SIG_IGN);
    self.terminateSignal =
        dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGTERM, 0, dispatch_get_main_queue());
    self.interruptSignal =
        dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGINT, 0, dispatch_get_main_queue());
    // The system asking, as at logout, is not held up by a question.
    dispatch_source_set_event_handler(self.terminateSignal, ^{
      emit(@"quit-now", @"");
    });
    dispatch_source_set_event_handler(self.interruptSignal, ^{
      emit(@"quit-now", @"");
    });
    dispatch_resume(self.terminateSignal);
    dispatch_resume(self.interruptSignal);
}
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    Class sparkle = NSClassFromString(@"SPUStandardUpdaterController");
    if (sparkle)
        self.updaterController = [[sparkle alloc] initWithStartingUpdater:YES
                                                          updaterDelegate:self
                                                       userDriverDelegate:self];
    if (NSBundle.mainBundle.bundleIdentifier) {
        self.canNotify = YES;
        UNUserNotificationCenter *center = UNUserNotificationCenter.currentNotificationCenter;
        center.delegate = self;
        [center requestAuthorizationWithOptions:UNAuthorizationOptionAlert | UNAuthorizationOptionSound
                              completionHandler:^(BOOL granted, NSError *error) {
                                (void)granted;
                                if (error)
                                    NSLog(@"runberth: notifications unavailable: %@", error);
                              }];
    }
    // Accessory apps show no menu bar, but its key equivalents still work in
    // the Settings window: Command-W closes it, Command-V pastes a token.
    NSMenu *mainMenu = [[NSMenu alloc] init];
    NSMenu *appMenu = [[NSMenu alloc] initWithTitle:@"Runberth"];
    [appMenu addItemWithTitle:@"Close Window" action:@selector(performClose:) keyEquivalent:@"w"];
    [mainMenu addItemWithTitle:@"Runberth" action:nil keyEquivalent:@""].submenu = appMenu;
    NSMenu *editMenu = [[NSMenu alloc] initWithTitle:@"Edit"];
    [editMenu addItemWithTitle:@"Undo" action:@selector(undo:) keyEquivalent:@"z"];
    [editMenu addItemWithTitle:@"Redo" action:@selector(redo:) keyEquivalent:@"Z"];
    [editMenu addItem:[NSMenuItem separatorItem]];
    [editMenu addItemWithTitle:@"Cut" action:@selector(cut:) keyEquivalent:@"x"];
    [editMenu addItemWithTitle:@"Copy" action:@selector(copy:) keyEquivalent:@"c"];
    [editMenu addItemWithTitle:@"Paste" action:@selector(paste:) keyEquivalent:@"v"];
    [editMenu addItemWithTitle:@"Select All" action:@selector(selectAll:) keyEquivalent:@"a"];
    [mainMenu addItemWithTitle:@"Edit" action:nil keyEquivalent:@""].submenu = editMenu;
    NSApp.mainMenu = mainMenu;
    self.status = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
    self.status.autosaveName = @"dev.runberth.app.status";
    self.status.button.image = trayIcon(@"idle", 0);
    self.status.button.imagePosition = NSImageOnly;
    self.status.button.toolTip = @"Runberth — connecting";
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Runberth"];
    menu.autoenablesItems = NO;
    menu.delegate = self;
    NSMenuItem *quit = [menu addItemWithTitle:@"Quit" action:@selector(quit:) keyEquivalent:@"q"];
    quit.target = self;
    self.status.menu = menu;
    emit(@"ready", @"");
}
// Opening the app again from Finder or Spotlight while it runs shows Settings.
- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)visible {
    emit(@"open-settings", @"");
    return NO;
}
- (void)menuWillOpen:(NSMenu *)menu {
    if (menu == self.status.menu)
        emit(@"menu-opened", @"");
}
- (void)choose:(NSMenuItem *)sender {
    emit(@"click", [NSString stringWithFormat:@"%ld", (long)sender.tag]);
}
- (void)quit:(id)sender {
    emit(@"quit", @"");
}
- (void)fill:(NSMenu *)menu items:(NSArray *)items {
    [menu removeAllItems];
    menu.autoenablesItems = NO;
    for (NSDictionary *spec in items) {
        if ([spec[@"separator"] boolValue]) {
            [menu addItem:[NSMenuItem separatorItem]];
            continue;
        }
        NSMenuItem *item = [menu addItemWithTitle:spec[@"label"] ?: @""
                                           action:@selector(choose:)
                                    keyEquivalent:@""];
        item.target = self;
        item.tag = [spec[@"id"] integerValue];
        item.enabled = [spec[@"enabled"] boolValue];
        // Information, as the server and its memory, is not a command turned
        // off: macOS would grey it out like one, so it keeps readable text.
        if ([spec[@"info"] boolValue])
            item.attributedTitle = [[NSAttributedString alloc]
                initWithString:item.title
                    attributes:@{
                        NSFontAttributeName : [NSFont menuFontOfSize:0],
                        NSForegroundColorAttributeName : NSColor.secondaryLabelColor,
                    }];
        if (spec[@"checked"])
            item.state = [spec[@"checked"] boolValue] ? NSControlStateValueOn : NSControlStateValueOff;
        NSArray *children = spec[@"children"];
        if ([children isKindOfClass:NSArray.class]) {
            item.action = nil;
            item.submenu = [[NSMenu alloc] initWithTitle:item.title];
            [self fill:item.submenu items:children];
        }
    }
}
- (void)showIcon:(NSString *)state {
    if ([state isEqualToString:self.iconState])
        return;
    self.iconState = state;
    [self.spinTimer invalidate];
    self.spinTimer = nil;
    self.status.button.image = trayIcon(state, 0);
    // With Reduce Motion on, the spinner badge holds still: the tooltip and
    // menu still say what runs.
    if (![state isEqualToString:@"running"] || NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion)
        return;
    // About 1.2 seconds a turn; the timer stops when the jobs do.
    self.spin = 0;
    self.spinTimer = [NSTimer timerWithTimeInterval:0.1
                                            repeats:YES
                                              block:^(NSTimer *timer) {
                                                (void)timer;
                                                self.spin = fmod(self.spin + 30, 360);
                                                self.status.button.image = trayIcon(@"running", self.spin);
                                              }];
    // Common modes keep it turning while the menu is open.
    [[NSRunLoop mainRunLoop] addTimer:self.spinTimer forMode:NSRunLoopCommonModes];
}
- (void)apply:(NSString *)json {
    if ([json isEqualToString:self.menuJSON])
        return;
    NSDictionary *spec = [NSJSONSerialization JSONObjectWithData:[json dataUsingEncoding:NSUTF8StringEncoding]
                                                         options:0
                                                           error:NULL];
    if (![spec isKindOfClass:NSDictionary.class])
        return;
    self.menuJSON = json;
    [self showIcon:spec[@"icon"]];
    NSString *badge = spec[@"badge"];
    self.status.button.title = badge.length ? badge : @"";
    self.status.button.imagePosition = badge.length ? NSImageLeft : NSImageOnly;
    self.status.button.toolTip = spec[@"tooltip"];
    // VoiceOver says the same: the server's state and the work under way.
    self.status.button.accessibilityLabel = spec[@"tooltip"];
    [self fill:self.status.menu items:spec[@"items"]];
}
// Show banners even though the app counts as active while its menu is open.
- (void)userNotificationCenter:(UNUserNotificationCenter *)center
       willPresentNotification:(UNNotification *)notification
         withCompletionHandler:(void (^)(UNNotificationPresentationOptions))completionHandler {
    completionHandler(UNNotificationPresentationOptionBanner | UNNotificationPresentationOptionList |
                      UNNotificationPresentationOptionSound);
}
- (void)userNotificationCenter:(UNUserNotificationCenter *)center
    didReceiveNotificationResponse:(UNNotificationResponse *)response
             withCompletionHandler:(void (^)(void))completionHandler {
    NSString *url = response.notification.request.content.userInfo[@"url"];
    if ([response.actionIdentifier isEqualToString:UNNotificationDefaultActionIdentifier] && url.length)
        [NSWorkspace.sharedWorkspace openURL:[NSURL URLWithString:url]];
    completionHandler();
}
// Sparkle's user driver: a menu bar app has no Dock icon to badge, so a
// scheduled update is shown in its own window right away.
/* Sparkle's SPUUpdaterDelegate: an update relaunches the app, which would
 * cut an install, cleanup, or connect short and could leave the server half
 * changed, so it waits until that work ends. */
- (BOOL)updater:(id)updater
    shouldPostponeRelaunchForUpdate:(id)item
                 untilInvokingBlock:(void (^)(void))installHandler {
    if (!changeRunning())
        return NO;
    self.postponedUpdate = installHandler;
    return YES;
}
/* After each change of the work under way: a postponed update goes ahead
 * once nothing changes the server. */
- (void)resumePostponedUpdate {
    if (!self.postponedUpdate || changeRunning())
        return;
    void (^install)(void) = self.postponedUpdate;
    self.postponedUpdate = nil;
    install();
}
- (BOOL)supportsGentleScheduledUpdateReminders {
    return YES;
}
- (BOOL)standardUserDriverShouldHandleShowingScheduledUpdate:(id)update
                                        andInImmediateFocus:(BOOL)immediateFocus {
    return YES;
}
@end

int native_run(void) {
    @autoreleasepool {
        tray = [[Tray alloc] init];
        [tray installSignalHandlers];
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        app.delegate = tray;
        [app finishLaunching];
        [app run];
    }
    return 0;
}

void native_stop(void) {
    // Stop the run loop rather than terminate, so Rust can return.
    [NSApp stop:nil];
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                        location:NSZeroPoint
                                   modifierFlags:0
                                       timestamp:0
                                    windowNumber:0
                                         context:nil
                                         subtype:0
                                           data1:0
                                           data2:0]
             atStart:NO];
}

void native_set_menu(const char *menu_json) {
    NSString *json = @(menu_json);
    dispatch_async(dispatch_get_main_queue(), ^{
      [tray apply:json];
    });
}

void native_notify(const char *title, const char *body, const char *url) {
    NSString *titleText = @(title), *bodyText = @(body), *link = @(url);
    dispatch_async(dispatch_get_main_queue(), ^{
      if (!tray.canNotify) {
          NSLog(@"runberth: %@ — %@", titleText, bodyText);
          return;
      }
      UNMutableNotificationContent *content = [[UNMutableNotificationContent alloc] init];
      content.title = titleText;
      content.body = bodyText;
      content.sound = UNNotificationSound.defaultSound;
      content.userInfo = @{@"url" : link};
      UNNotificationRequest *request =
          [UNNotificationRequest requestWithIdentifier:NSUUID.UUID.UUIDString content:content trigger:nil];
      [UNUserNotificationCenter.currentNotificationCenter addNotificationRequest:request
                                                           withCompletionHandler:^(NSError *error) {
                                                             if (error)
                                                                 NSLog(@"runberth: cannot notify: %@", error);
                                                           }];
    });
}

// SMAppService exists from macOS 13. A runtime class check stands in for
// @available, whose helper lives in clang's runtime that Rust does not link.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
int native_login_item(int action) {
    // SMAppService registers the running bundle; a bare binary has none.
    if (!NSClassFromString(@"SMAppService") || ![NSBundle.mainBundle.bundlePath hasSuffix:@".app"])
        return -1;
    SMAppService *service = SMAppService.mainAppService;
    NSError *error = nil;
    if (action == 1 && service.status != SMAppServiceStatusEnabled &&
        service.status != SMAppServiceStatusRequiresApproval && ![service registerAndReturnError:&error])
        NSLog(@"runberth: cannot enable Launch at Login: %@", error);
    else if (action == 0 && service.status != SMAppServiceStatusNotRegistered &&
             ![service unregisterAndReturnError:&error])
        NSLog(@"runberth: cannot disable Launch at Login: %@", error);
    // Registration may need the user's approval; take them straight there.
    if (action == 1 && service.status == SMAppServiceStatusRequiresApproval)
        [SMAppService openSystemSettingsLoginItems];
    switch (service.status) {
    case SMAppServiceStatusEnabled:
        return 1;
    case SMAppServiceStatusRequiresApproval:
        return 2;
    default:
        return 0;
    }
}
#pragma clang diagnostic pop

static NSDictionary *parse(NSString *json) {
    id value = [NSJSONSerialization JSONObjectWithData:[json dataUsingEncoding:NSUTF8StringEncoding]
                                               options:0
                                                 error:NULL];
    return [value isKindOfClass:NSDictionary.class] ? value : nil;
}

void native_show_settings(const char *window_json) {
    NSString *json = @(window_json);
    dispatch_async(dispatch_get_main_queue(), ^{
      if (!settings)
          settings = [[Settings alloc] init];
      [settings show:parse(json)];
    });
}

void native_settings_status(const char *status_json) {
    NSString *json = @(status_json);
    dispatch_async(dispatch_get_main_queue(), ^{
      NSDictionary *state = parse(json);
      [settings status:state];
      // The Activity window follows the work with or without Settings.
      if (state[@"activities"]) {
          [activityWindow() update:state[@"activities"]];
          [tray resumePostponedUpdate];
      }
    });
}

void native_confirm_quit(const char *running) {
    NSString *titles = @(running);
    dispatch_async(dispatch_get_main_queue(), ^{
      NSAlert *alert = [[NSAlert alloc] init];
      alert.alertStyle = NSAlertStyleWarning;
      alert.messageText = @"Runberth is still working";
      alert.informativeText = [titles stringByAppendingString:
                                          @"\n\nQuitting stops this work partway, which can leave the server "
                                          @"half changed. Keep Runberth running until it ends."];
      // Return keeps it running; quitting takes a deliberate choice.
      [alert addButtonWithTitle:@"Keep Running"];
      NSButton *quit = [alert addButtonWithTitle:@"Quit Anyway"];
      quit.hasDestructiveAction = YES;
      quit.keyEquivalent = @"";
      [NSApp activateIgnoringOtherApps:YES];
      if ([alert runModal] == NSAlertSecondButtonReturn)
          emit(@"quit-now", @"");
    });
}

void native_show_activity(unsigned long long id) {
    dispatch_async(dispatch_get_main_queue(), ^{
      [activityWindow() showActivity:@(id)];
    });
}

void native_set_update_checks(int enabled) {
    [[tray.updaterController valueForKey:@"updater"] setValue:@(enabled != 0)
                                                       forKey:@"automaticallyChecksForUpdates"];
}

int native_has_updater(void) {
    return tray.updaterController != nil;
}

void native_check_updates(void) {
    [tray.updaterController checkForUpdates:nil];
}
