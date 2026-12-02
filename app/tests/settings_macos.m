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
            puts("Settings construction, status transitions, and disclosure passed");
            return 0;
        } @catch (NSException *exception) {
            fprintf(stderr, "%s: %s\n", exception.name.UTF8String, exception.reason.UTF8String);
            return 1;
        }
    }
}
