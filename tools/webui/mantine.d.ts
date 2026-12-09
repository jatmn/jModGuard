import type {
  ComponentPropsWithoutRef,
  ComponentType,
  ElementType,
  ReactNode,
} from "react";
import type {
  ActionIconProps,
  BadgeProps,
  BoxComponentProps,
  ButtonProps,
  PaperProps,
  UnstyledButtonProps,
} from "@mantine/core";

export {
  Checkbox,
  FocusTrap,
  MantineProvider,
  Modal,
  NativeSelect,
  Progress,
  Switch,
  Table,
  TextInput,
  Textarea,
  Tooltip,
} from "@mantine/core";
export { Notifications, notifications } from "@mantine/notifications";

// Mantine polymorphic components expose generic call signatures that do not
// match React.createElement's FunctionComponent overload directly. Re-export
// them with explicit createElement-compatible prop types preserving Mantine's
// own component prop checking.
type PolymorphicCreateElementProps<DefaultEl extends ElementType, BaseProps> =
  BaseProps &
  Omit<ComponentPropsWithoutRef<DefaultEl>, keyof BaseProps> & {
    component?: ElementType;
    href?: string;
    rel?: string;
    target?: string;
    type?: "button" | "submit" | "reset";
    disabled?: boolean;
    children?: ReactNode;
    [key: `data-${string}`]: string | number | boolean | undefined;
    [key: `aria-${string}`]: string | number | boolean | undefined;
  };

export const ActionIcon: ComponentType<PolymorphicCreateElementProps<"button", ActionIconProps>>;
export const Badge: ComponentType<PolymorphicCreateElementProps<"div", BadgeProps>>;
export const Box: ComponentType<PolymorphicCreateElementProps<"div", BoxComponentProps>>;
export const Button: ComponentType<PolymorphicCreateElementProps<"button", ButtonProps>>;
export const Paper: ComponentType<PolymorphicCreateElementProps<"div", PaperProps>>;
export const UnstyledButton: ComponentType<PolymorphicCreateElementProps<"button", UnstyledButtonProps>>;
