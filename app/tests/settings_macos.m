// Standalone AppKit smoke test: no SSH, GitHub, or settings-file writes.
#include "../native/macos.m"

void runberth_app_event(const char *kind, const char *value) {
    (void)kind;
    (void)value;
}

int main(void) {
    @autoreleasepool {
        @try {
            [NSApplication sharedApplication];
            Settings *subject = [[Settings alloc] init];
            [subject build];
            subject.host.stringValue = @"example.test";
            subject.user.stringValue = @"ubuntu";
            subject.port.stringValue = @"22";
            subject.key.stringValue = @"";
            NSDictionary *connection = @{@"host": @"example.test", @"user": @"ubuntu",
                                         @"port": @22, @"key": NSNull.null};
            for (NSString *state in @[@"absent", @"installed", @"unavailable", @"unreachable"]) {
                [subject status:@{@"server_state": @{@"state": state, @"connection": connection,
                    @"version": @"0.2.5", @"detail": @"Host key verification failed."}}];
                [subject.window.contentView layoutSubtreeIfNeeded];
                if ([state isEqualToString:@"unavailable"] &&
                    (subject.installButton.hidden || !subject.installButton.enabled))
                    return 2;
                subject.detailsButton.state = NSControlStateValueOn;
                [subject toggleConnectionDetails:subject.detailsButton];
                subject.detailsButton.state = NSControlStateValueOff;
                [subject toggleConnectionDetails:subject.detailsButton];
            }
            subject.host.stringValue = @"other.test";
            [subject refreshServer];
            if (subject.installButton.enabled || subject.cleanupButton.enabled)
                return 3;
            // Server has its own size; the other tabs share one width and
            // each sets the height. The top edge and centre stay, and every
            // tab's content fits inside its margins.
            // The window is not visible here, so the resize is immediate.
            NSTabViewController *tabs = (NSTabViewController *)subject.window.contentViewController;
            NSRect server = subject.window.frame;
            NSMutableSet *widths = [NSMutableSet set], *heights = [NSMutableSet set];
            NSMutableArray *sizes = [NSMutableArray array];
            for (NSInteger index = 0; index < (NSInteger)tabs.tabViewItems.count; index++) {
                tabs.selectedTabViewItemIndex = index;
                NSRect frame = subject.window.frame;
                if (fabs(NSMidX(frame) - NSMidX(server)) > 1 || fabs(NSMaxY(frame) - NSMaxY(server)) > 0.5)
                    return 4;
                if (index > 0)
                    [widths addObject:@(NSWidth(frame))];
                NSRect content = [subject.window contentRectForFrameRect:frame];
                NSSize fitting = fittingTab(tabs.tabViewItems[index]);
                if (fitting.width + 60 > NSWidth(content) + 0.5 || fitting.height + 40 > NSHeight(content) + 0.5) {
                    fprintf(stderr, "%s: content %.1f×%.1f does not fit the window's %.0f×%.0f\n",
                            tabs.tabViewItems[index].label.UTF8String, fitting.width, fitting.height,
                            NSWidth(content), NSHeight(content));
                    return 6;
                }
                [heights addObject:@(NSHeight(frame))];
                [sizes addObject:[NSString stringWithFormat:@"%@ %.0f×%.0f", tabs.tabViewItems[index].label,
                                  NSWidth(frame), NSHeight(frame)]];
            }
            tabs.selectedTabViewItemIndex = 0;
            if (widths.count != 1 || [widths containsObject:@(NSWidth(server))] || heights.count < 2 ||
                !NSEqualSizes(subject.window.frame.size, server.size))
                return 5;
            printf("Tab sizes: %s\n", [sizes componentsJoinedByString:@", "].UTF8String);
            puts("Settings construction, status transitions, disclosure, and tab sizes passed");
            return 0;
        } @catch (NSException *exception) {
            fprintf(stderr, "%s: %s\n", exception.name.UTF8String, exception.reason.UTF8String);
            return 1;
        }
    }
}
