#import "Motor.h"

@interface Car : NSObject
@property (nonatomic, strong) Motor *motor;
- (void)drive;
@end

@implementation Car
- (void)drive { [self.motor startWithSpeed:3]; }
@end
